//! Command execution and dispatch.
//!
//! Takes a parsed `Pipeline` and runs it. Shell-owned builtins run in-process.
//! When the platform supplies a [`Launcher`], every other command is started as
//! a separate program and the shell waits for that exact child.
//!
//! Pipelines and redirections are parsed but not executed yet. They are
//! rejected before anything runs, so a line such as `echo hi > out` never
//! silently executes only part of what the user typed.

use alloc::vec::Vec;
use alloc::string::String;
use crate::parse::Pipeline;
use crate::io::WriteStr;
use crate::builtins::{self, BuiltinResult};
use crate::readline::History;

/// Result of executing a pipeline.
pub struct ExecResult {
    pub exit_code: i32,
    pub should_exit: bool,
}

/// Exit status reported when a command line uses syntax the executor does not
/// support yet (pipes, redirections). Matches the shell usage-error status.
pub const UNSUPPORTED_SYNTAX_STATUS: i32 = 2;

/// Exit status for a command that could not be found.
pub const NOT_FOUND_STATUS: i32 = 127;

/// Outcome of starting an external program.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// The program ran and exited with this status.
    Exited(i32),
    /// The shell could not start or wait for the program. The launcher has
    /// already reported the reason; this is the status to record.
    Failed(i32),
}

/// Platform hook that runs a program outside the shell process.
///
/// `argv[0]` is the command name exactly as typed. `env` holds `NAME=value`
/// entries that become the child's environment.
pub trait Launcher {
    fn launch(
        &mut self,
        argv: &[String],
        env: &[String],
        writer: &mut dyn WriteStr,
    ) -> LaunchOutcome;
}

/// Execute a parsed pipeline using builtins only.
///
/// This is the host/unit-test configuration: commands that are not builtins
/// report `command not found`.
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
/// `echo`, `true`, `false` and `printenv` are always external programs.
pub fn execute_with(
    pipeline: &Pipeline,
    env: &mut Vec<String>,
    history: &History,
    writer: &mut dyn WriteStr,
    launcher: Option<&mut dyn Launcher>,
) -> ExecResult {
    if pipeline.commands.is_empty() {
        return ExecResult {
            exit_code: 0,
            should_exit: false,
        };
    }

    if let Some(feature) = unsupported_feature(pipeline) {
        writer.write_str("vish: ");
        writer.write_str(feature);
        writer.write_str(" not supported yet; nothing was run\r\n");
        return ExecResult {
            exit_code: UNSUPPORTED_SYNTAX_STATUS,
            should_exit: false,
        };
    }

    let cmd = &pipeline.commands[0];

    if cmd.argv.is_empty() {
        // Empty command (blank line)
        return ExecResult {
            exit_code: 0,
            should_exit: false,
        };
    }

    let name = &cmd.argv[0];
    let args = &cmd.argv[1..];

    // Special handling for "history": pass the History struct
    if name == "history" {
        let code = builtins::history_builtin::show_history(history, writer);
        return ExecResult {
            exit_code: code,
            should_exit: false,
        };
    }

    if let Some(launcher) = launcher {
        if !builtins::is_shell_builtin(name) {
            let code = match launcher.launch(&cmd.argv, env, writer) {
                LaunchOutcome::Exited(code) | LaunchOutcome::Failed(code) => code,
            };
            return ExecResult {
                exit_code: code,
                should_exit: false,
            };
        }
    }

    match builtins::dispatch(name, args, env, writer) {
        BuiltinResult::Handled(code) => ExecResult {
            exit_code: code,
            should_exit: false,
        },
        BuiltinResult::Exit(code) => ExecResult {
            exit_code: code,
            should_exit: true,
        },
        BuiltinResult::NotFound => {
            writer.write_str(name);
            writer.write_str(": command not found\r\n");
            ExecResult {
                exit_code: NOT_FOUND_STATUS,
                should_exit: false,
            }
        }
    }
}

/// Name the first parsed feature the executor cannot honour yet.
fn unsupported_feature(pipeline: &Pipeline) -> Option<&'static str> {
    if pipeline.commands.len() > 1 {
        return Some("pipelines are");
    }
    if pipeline.commands.iter().any(|cmd| !cmd.redirects.is_empty()) {
        return Some("redirections are");
    }
    None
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
    use crate::io::StringWriter;
    use crate::parse::parse_line;

    #[test]
    fn test_echo() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("echo hello world").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, 0);
        assert!(!result.should_exit);
        assert_eq!(w.buf, "hello world\r\n");
    }

    #[test]
    fn test_true() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("true").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, 0);
    }

    #[test]
    fn test_false() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("false").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, 1);
    }

    #[test]
    fn test_unknown_command() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("nonexistent_cmd_xyz").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, 127);
        assert!(w.buf.contains("command not found"));
    }

    #[test]
    fn test_empty() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, 0);
    }

    #[test]
    fn test_exit() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("exit 42").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert!(result.should_exit);
        assert_eq!(result.exit_code, 42);
    }

    struct RecordingLauncher {
        calls: Vec<(Vec<String>, Vec<String>)>,
        status: i32,
    }

    impl Launcher for RecordingLauncher {
        fn launch(
            &mut self,
            argv: &[String],
            env: &[String],
            _writer: &mut dyn WriteStr,
        ) -> LaunchOutcome {
            self.calls.push((argv.to_vec(), env.to_vec()));
            LaunchOutcome::Exited(self.status)
        }
    }

    fn run_with(line: &str, env: &mut Vec<String>, launcher: &mut RecordingLauncher) -> (ExecResult, String) {
        let mut w = StringWriter::new();
        let h = History::new(4);
        let pipeline = parse_line(line).unwrap();
        let result = execute_with(&pipeline, env, &h, &mut w, Some(launcher));
        (result, w.buf)
    }

    #[test]
    fn launcher_runs_utilities_externally_with_quoted_argv_and_env() {
        let mut env = vec![String::from("PATH=/bin")];
        let mut launcher = RecordingLauncher { calls: Vec::new(), status: 7 };
        let (result, out) = run_with("echo 'a  b' \"c d\"", &mut env, &mut launcher);
        assert_eq!(result.exit_code, 7);
        assert!(!result.should_exit);
        assert_eq!(out, "", "builtin echo must not run when a launcher exists");
        assert_eq!(launcher.calls.len(), 1);
        assert_eq!(launcher.calls[0].0, vec!["echo", "a  b", "c d"]);
        assert_eq!(launcher.calls[0].1, vec!["PATH=/bin"]);
    }

    #[test]
    fn launcher_receives_true_false_and_printenv() {
        let mut env = Vec::new();
        let mut launcher = RecordingLauncher { calls: Vec::new(), status: 0 };
        for line in ["true", "false", "printenv HOME", "/bin/echo x"] {
            run_with(line, &mut env, &mut launcher);
        }
        let names: Vec<&str> = launcher.calls.iter().map(|c| c.0[0].as_str()).collect();
        assert_eq!(names, vec!["true", "false", "printenv", "/bin/echo"]);
    }

    #[test]
    fn shell_builtins_stay_in_process_with_launcher() {
        let mut env = Vec::new();
        let mut launcher = RecordingLauncher { calls: Vec::new(), status: 0 };
        let (result, _) = run_with("export GREETING='hello  world'", &mut env, &mut launcher);
        assert_eq!(result.exit_code, 0);
        let (result, _) = run_with("exit 3", &mut env, &mut launcher);
        assert!(result.should_exit);
        assert_eq!(result.exit_code, 3);
        assert!(launcher.calls.is_empty());
        assert_eq!(env, vec!["GREETING=hello  world"]);
    }

    #[test]
    fn pipelines_and_redirections_are_rejected_before_running_anything() {
        let mut env = Vec::new();
        let mut launcher = RecordingLauncher { calls: Vec::new(), status: 0 };
        for line in ["echo a | echo b", "echo hi > out", "true < in", "export A=1 > out"] {
            let (result, out) = run_with(line, &mut env, &mut launcher);
            assert_eq!(result.exit_code, UNSUPPORTED_SYNTAX_STATUS, "{line}");
            assert!(out.contains("not supported yet; nothing was run"), "{line}: {out}");
        }
        assert!(launcher.calls.is_empty());
        assert!(env.is_empty(), "a rejected line must not change shell state");
    }

    #[test]
    fn builtin_only_mode_also_rejects_partial_pipeline_execution() {
        let mut w = StringWriter::new();
        let mut env = Vec::new();
        let h = History::new(4);
        let pipeline = parse_line("echo leaked | true").unwrap();
        let result = execute(&pipeline, &mut env, &h, &mut w);
        assert_eq!(result.exit_code, UNSUPPORTED_SYNTAX_STATUS);
        assert!(!w.buf.contains("leaked"));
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
