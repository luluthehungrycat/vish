//! Starting external programs on VIBIX: fork, exec and waitpid.
//!
//! Contract (see vibix `SYSCALL.md`, "Process startup"):
//! - fork (8) returns the child PID to the parent and 0 to the child. The
//!   child resumes after the `syscall` instruction on a copy of the parent's
//!   stack; every other register starts at zero.
//! - exec (9) takes a NUL-terminated path, a NULL-terminated argv array and a
//!   NULL-terminated envp array. It returns only on failure (negative errno).
//! - waitpid (10) returns the reaped PID and stores the exit status. When the
//!   child is still running, the kernel blocks the caller and resumes the
//!   syscall with 0, so the caller must call waitpid again.
//! - A syscall that blocks resumes with every general-purpose register except
//!   RAX cleared. The wrapper below therefore saves the callee-saved
//!   registers on the user stack around every `syscall`.
//!
//! - pipe (20), open (12), close (13), dup (18) and dup2 (19) operate on the
//!   calling process's descriptor table; fork copies it and exec closes
//!   every descriptor above 2.
//!
//! Everything the child needs (C strings, pointer arrays, candidate paths,
//! the descriptor moves and the error messages) is built before fork.
//! Between fork and exec the child only calls dup2, exec, write and exit; it
//! never allocates. Child-side errors go to stderr (fd 2).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use vish::exec::{candidate_paths, Errno, Fd, FdMove, Launcher, OpenMode, NOT_FOUND_STATUS};
use vish::io::WriteStr;

const SYS_EXIT: usize = 0;
const SYS_WRITE: usize = 1;
const SYS_FORK: usize = 8;
const SYS_EXEC: usize = 9;
const SYS_WAITPID: usize = 10;
const SYS_OPEN: usize = 12;
const SYS_CLOSE: usize = 13;
const SYS_READ: usize = 14;
const SYS_DUP: usize = 18;
const SYS_DUP2: usize = 19;
const SYS_PIPE: usize = 20;
const SYS_CHDIR: usize = 23;
const SYS_ISATTY: usize = 24;
const SYS_TCGETATTR: usize = 25;
const SYS_TCSETATTR: usize = 26;
const SYS_GETCWD: usize = 27;
const SYS_GETPID: usize = 3;
const SYS_IOCTL: usize = 34;
const SYS_SETPGID: usize = 36;
const SYS_GETPGID: usize = 37;
const SYS_SIGACTION: usize = 29;
const SIGINT: usize = 2;
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;
/// ioctl request: make the group in the 4-byte argument the terminal's
/// foreground group, which receives Ctrl-C (SIGINT).
const TIOCGPGRP: usize = 0x540F;
const TIOCSPGRP: usize = 0x5410;

const ENOENT: isize = 2;
const EBADF: Errno = 9;
const EAGAIN: isize = 11;

// VIBIX open flags (SYSCALL.md, "open").
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_APPEND: usize = 0x0008;
const O_CREAT: usize = 0x0200;
const O_TRUNC: usize = 0x0400;
/// Exit status for a program that exists but could not be started.
const CANNOT_EXECUTE_STATUS: i32 = 126;

core::arch::global_asm!(
    ".section .text.vibix_syscall3,\"ax\"",
    ".global vibix_syscall3",
    ".type vibix_syscall3,@function",
    // vibix_syscall3(number, a, b, c) -> rax
    "vibix_syscall3:",
    "push rbx",
    "push rbp",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov rax, rdi",
    "mov rdi, rsi",
    "mov rsi, rdx",
    "mov rdx, rcx",
    "syscall",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbp",
    "pop rbx",
    "ret",
    ".size vibix_syscall3, .-vibix_syscall3",
);

extern "C" {
    fn vibix_syscall3(number: usize, a: usize, b: usize, c: usize) -> isize;
}

/// c_lflag bits the VIBIX tty honours (SYSCALL.md, tcsetattr).
const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
/// Offset of c_lflag in the 60-byte termios structure.
const LFLAG_OFFSET: usize = 12;

/// The shell's terminal on fd 0.
///
/// While a line is being typed the shell edits it itself (history, arrow
/// keys), so the tty is raw: no line buffering and no kernel echo. Ctrl-C
/// still raises SIGINT. Before a command runs the tty is put back into
/// cooked mode so programs read whole, echoed lines — whatever mode the shell
/// inherited, including a raw mode left behind by a crashed program.
pub struct Terminal {
    termios: [u8; 60],
}

impl Terminal {
    /// `None` when fd 0 is not a terminal (input from a pipe or file).
    pub fn open() -> Option<Self> {
        if syscall3(SYS_ISATTY, 0, 0, 0) != 1 {
            return None;
        }
        let mut termios = [0u8; 60];
        if syscall3(SYS_TCGETATTR, 0, termios.as_mut_ptr() as usize, 0) < 0 {
            return None;
        }
        Some(Terminal { termios })
    }

    fn set_lflag(&mut self, update: impl Fn(u32) -> u32) {
        let range = LFLAG_OFFSET..LFLAG_OFFSET + 4;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&self.termios[range.clone()]);
        let lflag = update(u32::from_ne_bytes(bytes));
        self.termios[range].copy_from_slice(&lflag.to_ne_bytes());
        syscall3(SYS_TCSETATTR, 0, self.termios.as_ptr() as usize, 0);
    }

    /// Raw input for the shell's own line editor.
    pub fn raw(&mut self) {
        self.set_lflag(|lflag| (lflag & !(ICANON | ECHO)) | ISIG);
    }

    /// Cooked input for the programs the shell starts.
    pub fn cooked(&mut self) {
        self.set_lflag(|lflag| lflag | ICANON | ECHO | ISIG);
    }
}

fn syscall3(number: usize, a: usize, b: usize, c: usize) -> isize {
    unsafe { vibix_syscall3(number, a, b, c) }
}

/// Write all of `bytes` to `fd`, retrying after the kernel blocked us.
fn raw_write(fd: usize, bytes: &[u8]) {
    let mut written = 0;
    while written < bytes.len() {
        let count = syscall3(SYS_WRITE, fd, bytes[written..].as_ptr() as usize, bytes.len() - written);
        if count == -EAGAIN {
            continue;
        }
        if count <= 0 {
            break;
        }
        written += count as usize;
    }
}

/// Convert a raw syscall result into a descriptor or a positive errno.
fn fd_result(raw: isize) -> Result<Fd, Errno> {
    if raw < 0 {
        Err((-raw) as Errno)
    } else {
        Ok(raw as Fd)
    }
}

fn child_exit(code: i32) -> ! {
    syscall3(SYS_EXIT, code as usize, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn c_string(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 1);
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    bytes
}

/// NUL-terminated strings plus the NULL-terminated pointer array into them.
struct CVector {
    _strings: Vec<Vec<u8>>,
    pointers: Vec<*const u8>,
}

impl CVector {
    fn new(items: &[String]) -> Option<CVector> {
        let mut strings = Vec::with_capacity(items.len());
        for item in items {
            if item.as_bytes().contains(&0) {
                return None;
            }
            strings.push(c_string(item));
        }
        let mut pointers: Vec<*const u8> = strings.iter().map(|s| s.as_ptr()).collect();
        pointers.push(core::ptr::null());
        Some(CVector { _strings: strings, pointers })
    }

    fn as_ptr(&self) -> usize {
        self.pointers.as_ptr() as usize
    }
}

/// Make `pgid` the terminal's foreground group. Errors are ignored: fd 0 may
/// not be a terminal, and a group whose members all exited is refused.
/// The terminal's foreground process group (0 = none set).
fn foreground() -> u64 {
    let mut raw = [0u8; 4];
    if syscall3(SYS_IOCTL, 0, TIOCGPGRP, raw.as_mut_ptr() as usize) < 0 {
        return 0;
    }
    u32::from_ne_bytes(raw) as u64
}

fn set_foreground(pgid: u64) {
    let raw = (pgid as u32).to_ne_bytes();
    syscall3(SYS_IOCTL, 0, TIOCSPGRP, raw.as_ptr() as usize);
}

/// Set the SIGINT disposition (VIBIX `struct sigaction`: handler, mask, flags).
fn set_sigint(handler: u64) {
    let action: [u64; 3] = [handler, 0, 0];
    syscall3(SYS_SIGACTION, SIGINT, action.as_ptr() as usize, 0);
}

/// Starts programs with fork + exec and waits for exactly that child.
///
/// Every pipeline is one job: its stages share a process group whose id is
/// the first stage's PID, and that group is the terminal's foreground group
/// while the job runs, so Ctrl-C interrupts every stage. The shell has a
/// group of its own and takes the foreground back when the job is reaped.
///
/// Only a shell whose stdin is the terminal does this, and only if it is not
/// a later member of another shell's foreground job. A terminal shell that
/// leads a pipeline (`vish > /dev/ttyS0 | yes`) cannot tell that from being
/// started alone, so it does make groups for its own jobs: Ctrl-C at its
/// prompt reaches only those, and the later stages run until it exits,
/// when its group is the foreground again and Ctrl-C ends them. A shell reading a pipe
/// or file (`... | vish`), or a terminal shell in such a job
/// (`yes | vish < /dev/ttyS0`), stays in the group it inherited, and so do
/// its children, so a Ctrl-C aimed at the outer job reaches all of them and
/// the outer shell gets the terminal back.
pub struct VibixLauncher {
    interactive: bool,
    shell_pgid: u64,
    job_pgid: u64,
}

impl VibixLauncher {
    /// On a terminal: put the shell in its own process group and in the
    /// foreground.
    pub fn new() -> Self {
        let shell_pgid = syscall3(SYS_GETPID, 0, 0, 0) as u64;
        // A shell that leads its group (started alone by a shell) or whose
        // group is not the foreground one (started by VIBIT) manages jobs.
        // A later stage of a foreground pipeline does not: moving out of
        // that group would leave the earlier stages behind a foreground
        // group that dies with this shell.
        let inherited = syscall3(SYS_GETPGID, 0, 0, 0) as u64;
        let interactive = syscall3(SYS_ISATTY, 0, 0, 0) == 1
            && (inherited == shell_pgid || foreground() != inherited);
        if interactive {
            syscall3(SYS_SETPGID, 0, 0, 0);
            set_foreground(shell_pgid);
        }
        VibixLauncher { interactive, shell_pgid, job_pgid: 0 }
    }
}

impl Launcher for VibixLauncher {
    fn begin_job(&mut self) {
        self.job_pgid = 0;
    }

    fn end_job(&mut self) {
        if self.interactive {
            set_foreground(self.shell_pgid);
        }
        self.job_pgid = 0;
    }

    fn spawn(
        &mut self,
        argv: &[String],
        env: &[String],
        moves: &[FdMove],
        writer: &mut dyn WriteStr,
    ) -> Result<u64, i32> {
        let name = match argv.first() {
            Some(name) => name.as_str(),
            None => return Err(0),
        };
        let (c_argv, c_env) = match (CVector::new(argv), CVector::new(env)) {
            (Some(a), Some(e)) => (a, e),
            _ => {
                writer.write_str("vish: argument contains a NUL byte\r\n");
                return Err(CANNOT_EXECUTE_STATUS);
            }
        };
        let paths: Vec<Vec<u8>> = candidate_paths(name, env).iter().map(|p| c_string(p)).collect();
        let not_found = format!("{}: command not found\r\n", name);
        let cannot_execute = format!("{}: cannot execute\r\n", name);
        let cannot_redirect = format!("{}: cannot set up redirection\r\n", name);

        // Until the new job owns the terminal, the foreground group is the
        // shell's, and the new child starts in it. A Ctrl-C in that window
        // must not kill the shell: ignore SIGINT until the handoff. The
        // child restores the default first thing, so it can always be
        // interrupted (in the shell's group it is part of the job anyway).
        //
        // The kernel drops a SIGINT that is pending while it is ignored at
        // the next syscall entry, so the child must not be in the
        // foreground group before its default is back. A pipe orders that:
        // the child restores SIGINT, joins the group and closes its end;
        // only then (end of file) does the shell hand over the terminal.
        // Without that pipe there is no safe order, so the job is not
        // started at all.
        let mut ready = None;
        if self.interactive {
            let mut ends = [0u32; 2];
            if syscall3(SYS_PIPE, ends.as_mut_ptr() as usize, 0, 0) < 0 {
                writer.write_str("vish: cannot start job: pipe failed\r\n");
                return Err(CANNOT_EXECUTE_STATUS);
            }
            ready = Some((ends[0] as usize, ends[1] as usize));
            set_sigint(SIG_IGN);
        }
        let pid = syscall3(SYS_FORK, 0, 0, 0);
        if pid < 0 {
            if let Some((read_end, write_end)) = ready {
                syscall3(SYS_CLOSE, read_end, 0, 0);
                syscall3(SYS_CLOSE, write_end, 0, 0);
            }
            if self.interactive {
                set_sigint(SIG_DFL);
            }
            writer.write_str("vish: fork failed\r\n");
            return Err(CANNOT_EXECUTE_STATUS);
        }
        if pid == 0 {
            // Child: no allocation from here on. Restore SIGINT, join the
            // job's group (the first stage starts it), then tell the shell.
            // Until then the job's group is not the foreground one, so no
            // Ctrl-C can reach this child while it still ignores SIGINT.
            if self.interactive {
                set_sigint(SIG_DFL);
                syscall3(SYS_SETPGID, 0, self.job_pgid as usize, 0);
                if let Some((read_end, write_end)) = ready {
                    syscall3(SYS_CLOSE, read_end, 0, 0);
                    syscall3(SYS_CLOSE, write_end, 0, 0);
                }
            }
            for movement in moves {
                if movement.source != movement.target
                    && syscall3(SYS_DUP2, movement.source as usize, movement.target as usize, 0) < 0
                {
                    raw_write(2, cannot_redirect.as_bytes());
                    child_exit(CANNOT_EXECUTE_STATUS);
                }
            }
            let mut all_missing = true;
            for path in &paths {
                let result = syscall3(SYS_EXEC, path.as_ptr() as usize, c_argv.as_ptr(), c_env.as_ptr());
                if result != -ENOENT {
                    all_missing = false;
                }
            }
            if all_missing {
                raw_write(2, not_found.as_bytes());
                child_exit(NOT_FOUND_STATUS);
            }
            raw_write(2, cannot_execute.as_bytes());
            child_exit(CANNOT_EXECUTE_STATUS);
        }
        let pid = pid as u64;
        if !self.interactive {
            return Ok(pid);
        }
        if let Some((read_end, write_end)) = ready {
            // End of file: the child is set up (or already gone).
            syscall3(SYS_CLOSE, write_end, 0, 0);
            let mut byte = [0u8; 1];
            while syscall3(SYS_READ, read_end, byte.as_mut_ptr() as usize, 1) == -EAGAIN {}
            syscall3(SYS_CLOSE, read_end, 0, 0);
        }
        // A first stage that died before its setpgid (a Ctrl-C while it was
        // still in the shell's group) never made the group: leave the job
        // without one, so the next stage starts it and gets the terminal.
        // getpgid also fails once the child has exited; then too the next
        // stage starts a fresh, live group.
        if self.job_pgid == 0 && syscall3(SYS_GETPGID, pid as usize, 0, 0) == pid as isize {
            self.job_pgid = pid;
            set_foreground(pid);
        }
        // The job owns the terminal now (or no stage is left in it); a SIGINT that reached the shell in
        // the window was dropped at the last syscall return.
        set_sigint(SIG_DFL);
        Ok(pid)
    }

    fn wait(&mut self, pid: u64, writer: &mut dyn WriteStr) -> i32 {
        loop {
            let mut status: u64 = 0;
            let result = syscall3(SYS_WAITPID, pid as usize, &mut status as *mut u64 as usize, 0);
            if result == pid as isize {
                return (status & 0xff) as i32;
            }
            if result == 0 {
                // The child was still running; the kernel blocked us until it
                // exited and resumed with 0. Ask again to reap it.
                continue;
            }
            writer.write_str("vish: lost track of child process\r\n");
            return CANNOT_EXECUTE_STATUS;
        }
    }

    fn pipe(&mut self) -> Result<(Fd, Fd), Errno> {
        let mut ends = [0u32; 2];
        let result = syscall3(SYS_PIPE, ends.as_mut_ptr() as usize, 0, 0);
        if result < 0 {
            return Err((-result) as Errno);
        }
        Ok((ends[0] as Fd, ends[1] as Fd))
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Fd, Errno> {
        if path.as_bytes().contains(&0) {
            return Err(ENOENT as Errno);
        }
        let flags = match mode {
            OpenMode::Read => O_RDONLY,
            OpenMode::Truncate => O_WRONLY | O_CREAT | O_TRUNC,
            OpenMode::Append => O_WRONLY | O_CREAT | O_APPEND,
        };
        let c_path = c_string(path);
        fd_result(syscall3(SYS_OPEN, c_path.as_ptr() as usize, flags, 0o644))
    }

    fn close(&mut self, fd: Fd) {
        syscall3(SYS_CLOSE, fd as usize, 0, 0);
    }

    fn dup(&mut self, fd: Fd) -> Result<Fd, Errno> {
        if fd < 0 {
            return Err(EBADF);
        }
        fd_result(syscall3(SYS_DUP, fd as usize, 0, 0))
    }

    fn dup2(&mut self, source: Fd, target: Fd) -> Result<(), Errno> {
        if source < 0 || target < 0 {
            return Err(EBADF);
        }
        fd_result(syscall3(SYS_DUP2, source as usize, target as usize, 0)).map(|_| ())
    }

    fn chdir(&mut self, path: &str) -> Result<String, Errno> {
        if path.as_bytes().contains(&0) {
            return Err(ENOENT as Errno);
        }
        let c_path = c_string(path);
        let raw = syscall3(SYS_CHDIR, c_path.as_ptr() as usize, 0, 0);
        if raw < 0 {
            return Err((-raw) as Errno);
        }
        let mut buf = [0u8; 256];
        let raw = syscall3(SYS_GETCWD, buf.as_mut_ptr() as usize, buf.len(), 0);
        if raw < 0 {
            return Err((-raw) as Errno);
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Ok(String::from_utf8_lossy(&buf[..len]).into_owned())
    }
}
