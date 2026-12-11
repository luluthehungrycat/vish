//! Command execution and dispatch.
//!
//! Takes a parsed `Pipeline` and runs it. Shell-owned builtins run in-process.
//! When the platform supplies a [`Launcher`], every other command is started as
//! a separate program and the shell waits for each child it started.
//!
//! Pipelines and redirections need a launcher, because they are built from
//! the platform's descriptor operations (`pipe`, `open`, `dup2`, `close`):
//!
//! - `a | b | c`: one pipe between neighbouring stages. Each child receives
//!   a list of [`FdMove`]s that it applies with `dup2` before `exec`; the
//!   kernel closes every descriptor above 2 on `exec`, so stray pipe ends do
//!   not leak into programs. The shell closes its own copies right after
//!   starting each stage, otherwise readers would never see end of file.
//! - Redirections are opened by the shell (so errors are reported before the
//!   program starts) and applied after the pipe plumbing, left to right:
//!   `cmd > f 2>&1` sends both streams to `f`, `cmd 2>&1 > f` only stdout.
//! - The status of a pipeline is the status of its last stage.
//! - A single shell builtin may use redirections: the shell saves the
//!   affected descriptors with `dup`, applies the moves to itself, runs the
//!   builtin and restores them. Builtins inside multi-stage pipelines are
//!   rejected (they would have to run in a forked copy of the shell).
//!
//! Without a launcher (host unit tests, Linux builtin mode) pipelines and
//! redirections are rejected before anything runs, so a line such as
//! `echo hi > out` never silently executes only part of what the user typed.

use alloc::string::String;
use alloc::vec::Vec;
use crate::builtins::{self, BuiltinResult};
use crate::io::WriteStr;
use crate::parse::{Pipeline, RedirectKind, SimpleCommand};
use crate::readline::History;

/// Result of executing a pipeline.
pub struct ExecResult {
    pub exit_code: i32,
    pub should_exit: bool,
}

/// Exit status for a command line the shell refuses to run (syntax or a
/// feature the current platform cannot provide). Matches the usage-error
/// status of other shells.
pub const UNSUPPORTED_SYNTAX_STATUS: i32 = 2;

/// Exit status for a command that could not be found.
pub const NOT_FOUND_STATUS: i32 = 127;

/// Exit status for a stage whose redirection or plumbing failed.
pub const REDIRECT_FAILED_STATUS: i32 = 1;

/// A file descriptor number on the target platform.
pub type Fd = i32;
pub const STDIN: Fd = 0;
pub const STDOUT: Fd = 1;
pub const STDERR: Fd = 2;

/// A positive errno value reported by a platform call.
pub type Errno = i32;

/// How a redirection target is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// `<`
    Read,
    /// `>` / `2>`: create or truncate, write only.
    Truncate,
    /// `>>` / `2>>`: create or append, write only.
    Append,
}

/// One descriptor move a child applies before `exec`: `dup2(source, target)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FdMove {
    pub source: Fd,
    pub target: Fd,
}

/// Process and descriptor services the executor builds pipelines from.
///
/// `argv[0]` is the command name exactly as typed. `env` holds `NAME=value`
/// entries that become the child's environment.
pub trait Launcher {
    /// Start `argv` as a separate program. The child applies `moves` in
    /// order, then executes the program. Returns the child's id, or the exit
    /// status to record when it could not be started (already reported).
    fn spawn(
        &mut self,
        argv: &[String],
        env: &[String],
        moves: &[FdMove],
        writer: &mut dyn WriteStr,
    ) -> Result<u64, i32>;

    /// Wait for a child returned by [`Launcher::spawn`] and return its
    /// exit status.
    fn wait(&mut self, pid: u64, writer: &mut dyn WriteStr) -> i32;

    /// A pipeline (job) is about to start its stages.
    fn begin_job(&mut self) {}

    /// Every stage of the current job has been reaped (or never started).
    fn end_job(&mut self) {}

    /// Create a pipe: `(read end, write end)`.
    fn pipe(&mut self) -> Result<(Fd, Fd), Errno>;

    /// Open a redirection target in the shell process.
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Fd, Errno>;

    /// Close a descriptor of the shell process.
    fn close(&mut self, fd: Fd);

    /// Duplicate `fd` onto the lowest free descriptor.
    fn dup(&mut self, fd: Fd) -> Result<Fd, Errno>;

    /// Make `target` refer to what `source` refers to.
    fn dup2(&mut self, source: Fd, target: Fd) -> Result<(), Errno>;

    /// Change the shell's working directory and return the new absolute
    /// directory as the kernel reports it.
    fn chdir(&mut self, path: &str) -> Result<String, Errno>;
}

/// Text for the errno values the shell reports.
pub fn errno_text(errno: Errno) -> &'static str {
    match errno {
        1 => "Operation not permitted",
        2 => "No such file or directory",
        9 => "Bad file descriptor",
        12 => "Out of memory",
        13 => "Permission denied",
        17 => "File exists",
        20 => "Not a directory",
        21 => "Is a directory",
        22 => "Invalid argument",
        23 => "Too many open files in system",
        24 => "Too many open files",
        27 => "File too large",
        28 => "No space left on device",
        30 => "Read-only file system",
        32 => "Broken pipe",
        36 => "File name too long",
        _ => "Input/output error",
    }
}

/// Execute a parsed pipeline using builtins only.
///
/// This is the host/unit-test configuration: commands that are not builtins
/// report `command not found`, and pipelines or redirections are rejected.
pub fn execute(
    pipeline: &Pipeline,
    env: &mut Vec<String>,
    history: &History,
    writer: &mut dyn WriteStr,
) -> ExecResult {
    execute_with(pipeline, env, history, writer, None)
}

/// Execute a parsed pipeline, starting non-builtin commands through
/// `launcher` when one is provided.
///
/// With a launcher, only shell-owned builtins (see
/// [`builtins::is_shell_builtin`]) run in-process; utility names such as
/// `echo`, `cat`, `true`, `false` and `printenv` are always external programs.
pub fn execute_with(
    pipeline: &Pipeline,
    env: &mut Vec<String>,
    history: &History,
    writer: &mut dyn WriteStr,
    launcher: Option<&mut dyn Launcher>,
) -> ExecResult {
    let commands = &pipeline.commands;
    if commands.is_empty() || (commands.len() == 1 && commands[0].argv.is_empty() && commands[0].redirects.is_empty()) {
        return status(0);
    }

    if let Err(message) = validate(pipeline) {
        return refuse(writer, &message);
    }

    let Some(launcher) = launcher else {
        if commands.len() > 1 {
            return refuse(writer, "pipelines need a process launcher; nothing was run");
        }
        if !commands[0].redirects.is_empty() {
            return refuse(writer, "redirections need a process launcher; nothing was run");
        }
        return run_builtin(None, &commands[0].argv, env, history, writer);
    };

    if commands.len() == 1 {
        let command = &commands[0];
        if command.argv.is_empty() {
            // `> file`: create/truncate the targets, run nothing.
            return match open_redirects(launcher, command, &mut Vec::new(), writer) {
                Ok(opened) => {
                    close_all(launcher, &opened);
                    status(0)
                }
                Err(code) => status(code),
            };
        }
        if runs_in_shell(&command.argv[0]) {
            return run_builtin_redirected(launcher, command, env, history, writer);
        }
    } else if let Some(command) = commands.iter().find(|c| runs_in_shell(&c.argv[0])) {
        let mut message = String::from(command.argv[0].as_str());
        message.push_str(": shell builtins cannot be part of a pipeline yet; nothing was run");
        return refuse(writer, &message);
    }

    status(run_pipeline(launcher, commands, env, writer))
}

fn status(exit_code: i32) -> ExecResult {
    ExecResult { exit_code, should_exit: false }
}

fn refuse(writer: &mut dyn WriteStr, message: &str) -> ExecResult {
    writer.write_str("vish: ");
    writer.write_str(message);
    writer.write_str("\r\n");
    status(UNSUPPORTED_SYNTAX_STATUS)
}

/// Commands that must run inside the shell process.
fn runs_in_shell(name: &str) -> bool {
    name == "history" || builtins::is_shell_builtin(name)
}

/// Reject descriptor duplications the executor does not implement, before
/// anything runs.
fn validate(pipeline: &Pipeline) -> Result<(), String> {
    for command in &pipeline.commands {
        for redirect in &command.redirects {
            match redirect.kind {
                RedirectKind::StderrMerge if redirect.target != "1" => {
                    return Err(alloc::format!("2>&{}: only 2>&1 is supported; nothing was run", redirect.target));
                }
                RedirectKind::StdoutMerge if redirect.target != "2" => {
                    return Err(alloc::format!(">&{}: only >&2 is supported; nothing was run", redirect.target));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn close_all(launcher: &mut dyn Launcher, fds: &[Fd]) {
    for &fd in fds {
        launcher.close(fd);
    }
}

/// Open the command's redirection targets and append the matching moves.
///
/// Returns the descriptors the shell opened (to close after the child has
/// started). On failure everything opened so far is closed, the error is
/// reported and the stage status is returned.
fn open_redirects(
    launcher: &mut dyn Launcher,
    command: &SimpleCommand,
    moves: &mut Vec<FdMove>,
    writer: &mut dyn WriteStr,
) -> Result<Vec<Fd>, i32> {
    let mut opened = Vec::new();
    for redirect in &command.redirects {
        let (mode, target) = match redirect.kind {
            RedirectKind::Input => (OpenMode::Read, STDIN),
            RedirectKind::Output => (OpenMode::Truncate, STDOUT),
            RedirectKind::Append => (OpenMode::Append, STDOUT),
            RedirectKind::StderrOutput => (OpenMode::Truncate, STDERR),
            RedirectKind::StderrAppend => (OpenMode::Append, STDERR),
            RedirectKind::StderrMerge => {
                moves.push(FdMove { source: STDOUT, target: STDERR });
                continue;
            }
            RedirectKind::StdoutMerge => {
                moves.push(FdMove { source: STDERR, target: STDOUT });
                continue;
            }
        };
        match launcher.open(&redirect.target, mode) {
            Ok(fd) => {
                opened.push(fd);
                moves.push(FdMove { source: fd, target });
            }
            Err(errno) => {
                close_all(launcher, &opened);
                writer.write_str("vish: ");
                writer.write_str(&redirect.target);
                writer.write_str(": ");
                writer.write_str(errno_text(errno));
                writer.write_str("\r\n");
                return Err(REDIRECT_FAILED_STATUS);
            }
        }
    }
    Ok(opened)
}

/// Run every stage, connected by pipes, and return the last stage's status.
fn run_pipeline(
    launcher: &mut dyn Launcher,
    commands: &[SimpleCommand],
    env: &[String],
    writer: &mut dyn WriteStr,
) -> i32 {
    launcher.begin_job();
    let code = run_stages(launcher, commands, env, writer);
    launcher.end_job();
    code
}

/// Start the stages of one pipeline and reap them.
fn run_stages(
    launcher: &mut dyn Launcher,
    commands: &[SimpleCommand],
    env: &[String],
    writer: &mut dyn WriteStr,
) -> i32 {
    let mut started: Vec<Result<u64, i32>> = Vec::with_capacity(commands.len());
    let mut upstream: Option<Fd> = None;

    for (index, command) in commands.iter().enumerate() {
        let last = index + 1 == commands.len();
        let (next_upstream, downstream) = if last {
            (None, None)
        } else {
            match launcher.pipe() {
                Ok((read_end, write_end)) => (Some(read_end), Some(write_end)),
                Err(errno) => {
                    writer.write_str("vish: pipe: ");
                    writer.write_str(errno_text(errno));
                    writer.write_str("\r\n");
                    if let Some(fd) = upstream {
                        launcher.close(fd);
                    }
                    // Stages already running see end of file or EPIPE now;
                    // reap them before reporting the failure.
                    wait_all(launcher, started, writer);
                    return REDIRECT_FAILED_STATUS;
                }
            }
        };

        let mut moves = Vec::new();
        if let Some(fd) = upstream {
            moves.push(FdMove { source: fd, target: STDIN });
        }
        if let Some(fd) = downstream {
            moves.push(FdMove { source: fd, target: STDOUT });
        }
        let outcome = match open_redirects(launcher, command, &mut moves, writer) {
            Ok(opened) => {
                let outcome = launcher.spawn(&command.argv, env, &moves, writer);
                close_all(launcher, &opened);
                outcome
            }
            Err(code) => Err(code),
        };
        // The child holds its own copies now. Closing ours lets the reader
        // see end of file once every writer has exited.
        if let Some(fd) = downstream {
            launcher.close(fd);
        }
        if let Some(fd) = upstream {
            launcher.close(fd);
        }
        upstream = next_upstream;
        started.push(outcome);
    }

    wait_all(launcher, started, writer)
}

/// Wait for every started stage in order; return the last stage's status.
fn wait_all(launcher: &mut dyn Launcher, started: Vec<Result<u64, i32>>, writer: &mut dyn WriteStr) -> i32 {
    let mut code = 0;
    for outcome in started {
        code = match outcome {
            Ok(pid) => launcher.wait(pid, writer),
            Err(code) => code,
        };
    }
    code
}

/// Run a shell builtin with its redirections applied to the shell itself.
fn run_builtin_redirected(
    launcher: &mut dyn Launcher,
    command: &SimpleCommand,
    env: &mut Vec<String>,
    history: &History,
    writer: &mut dyn WriteStr,
) -> ExecResult {
    if command.redirects.is_empty() {
        return run_builtin(Some(launcher), &command.argv, env, history, writer);
    }
    let mut moves = Vec::new();
    let opened = match open_redirects(launcher, command, &mut moves, writer) {
        Ok(opened) => opened,
        Err(code) => return status(code),
    };

    // Save every standard descriptor a move overwrites.
    let mut saved: Vec<(Fd, Fd)> = Vec::new();
    for movement in &moves {
        if saved.iter().any(|&(target, _)| target == movement.target) {
            continue;
        }
        match launcher.dup(movement.target) {
            Ok(copy) => saved.push((movement.target, copy)),
            Err(errno) => {
                restore(launcher, &saved);
                close_all(launcher, &opened);
                writer.write_str("vish: cannot save descriptor: ");
                writer.write_str(errno_text(errno));
                writer.write_str("\r\n");
                return status(REDIRECT_FAILED_STATUS);
            }
        }
    }

    let mut applied = true;
    for movement in &moves {
        if launcher.dup2(movement.source, movement.target).is_err() {
            applied = false;
            break;
        }
    }
    let result = if applied {
        run_builtin(Some(&mut *launcher), &command.argv, env, history, writer)
    } else {
        status(REDIRECT_FAILED_STATUS)
    };
    restore(launcher, &saved);
    close_all(launcher, &opened);
    if !applied {
        writer.write_str("vish: cannot redirect builtin output\r\n");
    }
    result
}

fn restore(launcher: &mut dyn Launcher, saved: &[(Fd, Fd)]) {
    for &(target, copy) in saved.iter().rev() {
        let _ = launcher.dup2(copy, target);
        launcher.close(copy);
    }
}

/// Run a builtin in the shell process.
fn run_builtin(
    launcher: Option<&mut dyn Launcher>,
    argv: &[String],
    env: &mut Vec<String>,
    history: &History,
    writer: &mut dyn WriteStr,
) -> ExecResult {
    let Some(name) = argv.first() else {
        return status(0);
    };
    if name == "history" {
        return status(builtins::history_builtin::show_history(history, writer));
    }
    if let (Some(launcher), "cd") = (launcher, name.as_str()) {
        return status(cd_with_launcher(launcher, &argv[1..], env, writer));
    }
    match builtins::dispatch(name, &argv[1..], env, writer) {
        BuiltinResult::Handled(code) => status(code),
        BuiltinResult::Exit(code) => ExecResult { exit_code: code, should_exit: true },
        BuiltinResult::NotFound => {
            writer.write_str(name);
            writer.write_str(": command not found\r\n");
            status(NOT_FOUND_STATUS)
        }
    }
}

/// `cd DIR` through the process launcher: the kernel owns the working
/// directory, so relative paths in later commands and redirections follow it.
/// `PWD` is set to the directory the kernel reports.
fn cd_with_launcher(
    launcher: &mut dyn Launcher,
    args: &[String],
    env: &mut Vec<String>,
    writer: &mut dyn WriteStr,
) -> i32 {
    let Some(target) = args.first() else {
        writer.write_str("cd: no directory argument\r\n");
        return 1;
    };
    match launcher.chdir(target) {
        Ok(cwd) => {
            let entry = alloc::format!("PWD={cwd}");
            match env.iter_mut().find(|e| e.starts_with("PWD=")) {
                Some(existing) => *existing = entry,
                None => env.push(entry),
            }
            0
        }
        Err(errno) => {
            writer.write_str("cd: ");
            writer.write_str(target);
            writer.write_str(": ");
            writer.write_str(errno_text(errno));
            writer.write_str("\r\n");
            1
        }
    }
}

/// Value of shell parameter `name` for `$NAME` expansion: `?` is the last
/// exit status, anything else an environment variable (None when unset).
pub fn parameter(env: &[String], last_status: i32, name: &str) -> Option<String> {
    if name == "?" {
        return Some(alloc::format!("{}", last_status));
    }
    env.iter()
        .find_map(|entry| entry.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
        .map(String::from)
}

/// Search path used when the environment has no `PATH`.
pub const DEFAULT_PATH: &str = "/bin";

/// Paths to try for `name`, in order.
///
/// A name containing `/` is used as given. Otherwise every non-empty entry of
/// `PATH` is tried, falling back to `/bin` when `PATH` is unset.
pub fn candidate_paths(name: &str, env: &[String]) -> Vec<String> {
    if name.contains('/') {
        return alloc::vec![String::from(name)];
    }
    let path = env
        .iter()
        .find_map(|entry| entry.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    path.split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| {
            if dir.ends_with('/') {
                alloc::format!("{}{}", dir, name)
            } else {
                alloc::format!("{}/{}", dir, name)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_come_from_env_and_last_status() {
        let env = alloc::vec![String::from("HOME=/root"), String::from("HOMEX=no")];
        assert_eq!(parameter(&env, 127, "?").as_deref(), Some("127"));
        assert_eq!(parameter(&env, 0, "HOME").as_deref(), Some("/root"));
        assert_eq!(parameter(&env, 0, "HOM"), None);
        assert_eq!(parameter(&env, 0, "NOPE"), None);
    }
    use crate::io::StringWriter;
    use crate::parse::parse_line;
    use alloc::vec;

    fn run(line: &str) -> (ExecResult, String) {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line(line).unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        (result, w.buf)
    }

    #[test]
    fn builtin_only_mode_runs_builtins() {
        let (result, out) = run("echo hello world");
        assert_eq!((result.exit_code, result.should_exit), (0, false));
        assert_eq!(out, "hello world\r\n");
        assert_eq!(run("true").0.exit_code, 0);
        assert_eq!(run("false").0.exit_code, 1);
        assert_eq!(run("").0.exit_code, 0);
        let (result, out) = run("nonexistent_cmd_xyz");
        assert_eq!(result.exit_code, 127);
        assert!(out.contains("command not found"));
        let (result, _) = run("exit 42");
        assert!(result.should_exit);
        assert_eq!(result.exit_code, 42);
    }

    #[test]
    fn builtin_only_mode_refuses_pipes_and_redirects_without_running() {
        for line in ["echo leaked | true", "echo leaked > out"] {
            let (result, out) = run(line);
            assert_eq!(result.exit_code, UNSUPPORTED_SYNTAX_STATUS, "{line}");
            assert!(out.contains("nothing was run"), "{line}: {out}");
            assert!(!out.contains("leaked"), "{line}: {out}");
        }
    }

    /// One recorded platform call.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Pipe(Fd, Fd),
        Open(String, OpenMode, Fd),
        Close(Fd),
        Dup(Fd, Fd),
        Dup2(Fd, Fd),
        Spawn(Vec<String>, Vec<FdMove>, u64),
        Wait(u64),
    }

    /// A fake OS with a real descriptor table: every descriptor names an
    /// object, so the tests check what each child's 0/1/2 end up pointing
    /// at, and that the shell leaks nothing.
    struct FakeOs {
        calls: Vec<Call>,
        table: Vec<Option<String>>,
        children: Vec<(u64, [Option<String>; 3], i32)>,
        next_pid: u64,
        pipes: u32,
        missing: Vec<&'static str>,
        statuses: Vec<(&'static str, i32)>,
        envs: Vec<Vec<String>>,
        /// ('b' | 'e', number of calls so far) for each begin_job/end_job.
        jobs: Vec<(char, usize)>,
    }

    impl FakeOs {
        fn new() -> Self {
            FakeOs {
                calls: Vec::new(),
                table: vec![Some("tty".into()), Some("tty".into()), Some("tty".into())],
                children: Vec::new(),
                next_pid: 100,
                pipes: 0,
                missing: Vec::new(),
                statuses: Vec::new(),
                envs: Vec::new(),
                jobs: Vec::new(),
            }
        }

        fn install(&mut self, object: String) -> Fd {
            let slot = self.table.iter().position(|o| o.is_none()).unwrap_or_else(|| {
                self.table.push(None);
                self.table.len() - 1
            });
            self.table[slot] = Some(object);
            slot as Fd
        }

        fn child_stdio(&self, index: usize) -> [&str; 3] {
            let io = &self.children[index].1;
            [io[0].as_deref().unwrap(), io[1].as_deref().unwrap(), io[2].as_deref().unwrap()]
        }

        fn open_count(&self) -> usize {
            self.table.iter().filter(|o| o.is_some()).count()
        }

        fn spawned(&self) -> Vec<String> {
            self.calls
                .iter()
                .filter_map(|c| match c {
                    Call::Spawn(argv, _, _) => Some(argv.join(" ")),
                    _ => None,
                })
                .collect()
        }
    }

    impl Launcher for FakeOs {
        fn spawn(&mut self, argv: &[String], env: &[String], moves: &[FdMove], _w: &mut dyn WriteStr) -> Result<u64, i32> {
            // The child starts with a copy of the shell's table, applies the
            // moves, and (like exec) keeps only 0..=2.
            let mut table = self.table.clone();
            for m in moves {
                let object = table[m.source as usize].clone();
                assert!(object.is_some(), "child dup2 from closed fd {}", m.source);
                table[m.target as usize] = object;
            }
            let pid = self.next_pid;
            self.next_pid += 1;
            let code = self
                .statuses
                .iter()
                .find(|(name, _)| *name == argv[0])
                .map(|(_, code)| *code)
                .unwrap_or(0);
            self.children.push((pid, [table[0].clone(), table[1].clone(), table[2].clone()], code));
            self.envs.push(env.to_vec());
            self.calls.push(Call::Spawn(argv.to_vec(), moves.to_vec(), pid));
            Ok(pid)
        }

        fn begin_job(&mut self) {
            self.jobs.push(('b', self.calls.len()));
        }

        fn end_job(&mut self) {
            self.jobs.push(('e', self.calls.len()));
        }

        fn wait(&mut self, pid: u64, _w: &mut dyn WriteStr) -> i32 {
            self.calls.push(Call::Wait(pid));
            self.children.iter().find(|c| c.0 == pid).map(|c| c.2).unwrap()
        }

        fn pipe(&mut self) -> Result<(Fd, Fd), Errno> {
            self.pipes += 1;
            let r = self.install(alloc::format!("pipe{}:r", self.pipes));
            let w = self.install(alloc::format!("pipe{}:w", self.pipes));
            self.calls.push(Call::Pipe(r, w));
            Ok((r, w))
        }

        fn open(&mut self, path: &str, mode: OpenMode) -> Result<Fd, Errno> {
            if self.missing.contains(&path) {
                return Err(2);
            }
            let fd = self.install(alloc::format!("file:{path}"));
            self.calls.push(Call::Open(path.into(), mode, fd));
            Ok(fd)
        }

        fn close(&mut self, fd: Fd) {
            assert!(self.table[fd as usize].is_some(), "double close of fd {fd}");
            self.table[fd as usize] = None;
            self.calls.push(Call::Close(fd));
        }

        fn dup(&mut self, fd: Fd) -> Result<Fd, Errno> {
            let object = self.table[fd as usize].clone().ok_or(9)?;
            let copy = self.install(object);
            self.calls.push(Call::Dup(fd, copy));
            Ok(copy)
        }

        fn dup2(&mut self, source: Fd, target: Fd) -> Result<(), Errno> {
            let object = self.table[source as usize].clone().ok_or(9)?;
            self.table[target as usize] = Some(object);
            self.calls.push(Call::Dup2(source, target));
            Ok(())
        }

        fn chdir(&mut self, path: &str) -> Result<String, Errno> {
            if self.missing.contains(&path) {
                return Err(2);
            }
            Ok(if path.starts_with('/') { path.into() } else { alloc::format!("/{path}") })
        }
    }

    #[test]
    fn cd_goes_through_the_launcher_and_sets_pwd() {
        let mut os = FakeOs::new();
        let mut env: Vec<String> = vec!["PWD=/".into()];
        let (result, out) = run_os("cd /tmp", &mut env, &mut os);
        assert_eq!((result.exit_code, out.as_str()), (0, ""));
        assert!(env.contains(&"PWD=/tmp".to_string()));
    }

    #[test]
    fn cd_reports_the_kernel_error_and_keeps_pwd() {
        let mut os = FakeOs::new();
        os.missing.push("/nope");
        let mut env: Vec<String> = vec!["PWD=/".into()];
        let (result, out) = run_os("cd /nope", &mut env, &mut os);
        assert_eq!(result.exit_code, 1);
        assert_eq!(out, "cd: /nope: No such file or directory\r\n");
        assert!(env.contains(&"PWD=/".to_string()));
    }

    #[test]
    fn errno_text_covers_writable_file_system_errors() {
        assert_eq!(errno_text(28), "No space left on device");
        assert_eq!(errno_text(27), "File too large");
        assert_eq!(errno_text(17), "File exists");
    }

    fn run_os(line: &str, env: &mut Vec<String>, os: &mut FakeOs) -> (ExecResult, String) {
        let mut w = StringWriter::new();
        let h = History::new(4);
        let pipeline = parse_line(line).unwrap();
        let result = execute_with(&pipeline, env, &h, &mut w, Some(os));
        (result, w.buf)
    }

    #[test]
    fn utilities_run_externally_with_quoted_argv_and_env() {
        let mut env = vec![String::from("PATH=/bin")];
        let mut os = FakeOs::new();
        os.statuses.push(("echo", 7));
        let (result, out) = run_os("echo 'a  b' \"c d\"", &mut env, &mut os);
        assert_eq!((result.exit_code, result.should_exit), (7, false));
        assert_eq!(out, "", "builtin echo must not run when a launcher exists");
        assert_eq!(os.spawned(), vec!["echo a  b c d"]);
        assert_eq!(os.envs, vec![vec![String::from("PATH=/bin")]]);
        assert_eq!(os.child_stdio(0), ["tty", "tty", "tty"]);
        for line in ["true", "false", "printenv HOME", "/bin/echo x", "cat"] {
            run_os(line, &mut env, &mut os);
        }
        let names: Vec<String> = os.spawned().iter().map(|s| s.split(' ').next().unwrap().into()).collect();
        assert_eq!(names, vec!["echo", "true", "false", "printenv", "/bin/echo", "cat"]);
    }

    #[test]
    fn shell_builtins_stay_in_process() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        let (result, _) = run_os("export GREETING='hello  world'", &mut env, &mut os);
        assert_eq!(result.exit_code, 0);
        let (result, _) = run_os("exit 3", &mut env, &mut os);
        assert!(result.should_exit);
        assert_eq!(result.exit_code, 3);
        assert!(os.calls.is_empty());
        assert_eq!(env, vec!["GREETING=hello  world"]);
    }

    #[test]
    fn each_pipeline_is_one_job_around_all_its_spawns_and_waits() {
        // The VIBIX launcher puts a job's stages in one process group and
        // hands it the terminal; the job must open before the first pipe or
        // spawn and close only after the last wait.
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        run_os("echo a | wc", &mut env, &mut os);
        let total = os.calls.len();
        assert_eq!(os.jobs, vec![('b', 0), ('e', total)]);
        assert!(matches!(os.calls.last(), Some(Call::Wait(_))));
        run_os("true", &mut env, &mut os);
        assert_eq!(os.jobs.len(), 4, "a single command is a job too");
    }

    #[test]
    fn two_stage_pipeline_connects_stdout_to_stdin_and_closes_shell_ends() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        os.statuses.push(("echo", 0));
        os.statuses.push(("wc", 5));
        let (result, out) = run_os("echo hello world | wc", &mut env, &mut os);
        assert_eq!(out, "");
        assert_eq!(result.exit_code, 5, "pipeline status is the last stage's");
        assert_eq!(os.child_stdio(0), ["tty", "pipe1:w", "tty"]);
        assert_eq!(os.child_stdio(1), ["pipe1:r", "tty", "tty"]);
        assert_eq!(os.open_count(), 3, "the shell must not keep pipe ends open");
        // The write end is closed before the reader is even started, and
        // both children are waited for in order.
        assert_eq!(
            os.calls,
            vec![
                Call::Pipe(3, 4),
                Call::Spawn(vec!["echo".into(), "hello".into(), "world".into()], vec![FdMove { source: 4, target: 1 }], 100),
                Call::Close(4),
                Call::Spawn(vec!["wc".into()], vec![FdMove { source: 3, target: 0 }], 101),
                Call::Close(3),
                Call::Wait(100),
                Call::Wait(101),
            ]
        );
    }

    #[test]
    fn three_stages_use_two_pipes() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        let (result, _) = run_os("yes | head -n 2 | wc -l", &mut env, &mut os);
        assert_eq!(result.exit_code, 0);
        assert_eq!(os.pipes, 2);
        assert_eq!(os.child_stdio(0), ["tty", "pipe1:w", "tty"]);
        assert_eq!(os.child_stdio(1), ["pipe1:r", "pipe2:w", "tty"]);
        assert_eq!(os.child_stdio(2), ["pipe2:r", "tty", "tty"]);
        assert_eq!(os.open_count(), 3);
    }

    #[test]
    fn redirections_apply_after_pipes_left_to_right() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        run_os("cat < /etc/motd | wc > /dev/null 2>&1", &mut env, &mut os);
        assert_eq!(os.child_stdio(0), ["file:/etc/motd", "pipe1:w", "tty"]);
        assert_eq!(os.child_stdio(1), ["pipe1:r", "file:/dev/null", "file:/dev/null"]);
        assert_eq!(os.open_count(), 3);

        let mut os = FakeOs::new();
        run_os("prog 2>&1 > /dev/null", &mut env, &mut os);
        assert_eq!(os.child_stdio(0), ["tty", "file:/dev/null", "tty"], "2>&1 before > keeps stderr on the tty");

        let mut os = FakeOs::new();
        run_os("echo oops >&2 2>> log", &mut env, &mut os);
        assert_eq!(os.child_stdio(0), ["tty", "tty", "file:log"]);
        assert!(os.calls.contains(&Call::Open("log".into(), OpenMode::Append, 3)));
    }

    #[test]
    fn failed_redirect_skips_only_that_stage_and_reports_errno() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        os.missing.push("/missing");
        let (result, out) = run_os("cat < /missing | wc", &mut env, &mut os);
        assert_eq!(out, "vish: /missing: No such file or directory\r\n");
        assert_eq!(os.spawned(), vec!["wc"], "the reader still runs and sees end of file");
        assert_eq!(result.exit_code, 0);
        assert_eq!(os.open_count(), 3);

        let mut os = FakeOs::new();
        os.missing.push("/missing");
        let (result, _) = run_os("wc < /missing", &mut env, &mut os);
        assert_eq!(result.exit_code, REDIRECT_FAILED_STATUS);
        assert!(os.spawned().is_empty());
    }

    #[test]
    fn builtin_redirect_is_applied_to_the_shell_and_restored() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        let (result, _) = run_os("help > /dev/null", &mut env, &mut os);
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            os.calls,
            vec![
                Call::Open("/dev/null".into(), OpenMode::Truncate, 3),
                Call::Dup(1, 4),
                Call::Dup2(3, 1),
                Call::Dup2(4, 1),
                Call::Close(4),
                Call::Close(3),
            ]
        );
        assert_eq!(os.table[1].as_deref(), Some("tty"));
        assert_eq!(os.open_count(), 3);
    }

    #[test]
    fn redirect_without_command_only_opens_targets() {
        let mut env = Vec::new();
        let mut os = FakeOs::new();
        let (result, _) = run_os("> /dev/null", &mut env, &mut os);
        assert_eq!(result.exit_code, 0);
        assert!(os.spawned().is_empty());
        assert_eq!(os.open_count(), 3);
    }

    #[test]
    fn builtins_in_pipelines_and_unknown_dups_are_refused_before_running() {
        let mut env = Vec::new();
        for line in ["export A=1 | wc", "echo a | cd /", "echo a 2>&3", "echo a >&1"] {
            let mut os = FakeOs::new();
            let (result, out) = run_os(line, &mut env, &mut os);
            assert_eq!(result.exit_code, UNSUPPORTED_SYNTAX_STATUS, "{line}");
            assert!(out.contains("nothing was run"), "{line}: {out}");
            assert!(os.calls.is_empty(), "{line}: {:?}", os.calls);
        }
        assert!(env.is_empty(), "a refused line must not change shell state");
    }

    #[test]
    fn candidate_paths_follow_path_and_default_to_bin() {
        let none: Vec<String> = Vec::new();
        assert_eq!(candidate_paths("echo", &none), vec![String::from("/bin/echo")]);
        let env = vec![String::from("HOME=/"), String::from("PATH=/usr/bin::/bin/")];
        assert_eq!(
            candidate_paths("echo", &env),
            vec![String::from("/usr/bin/echo"), String::from("/bin/echo")]
        );
        assert_eq!(candidate_paths("./prog", &env), vec![String::from("./prog")]);
        assert_eq!(candidate_paths("/bin/true", &env), vec![String::from("/bin/true")]);
    }
}
