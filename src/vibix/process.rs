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
//! Everything the child needs (C strings, pointer arrays, candidate paths
//! and the error message) is built before fork. Between fork and exec the
//! child only calls exec, write and exit; it never allocates.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use vish::exec::{candidate_paths, LaunchOutcome, Launcher, NOT_FOUND_STATUS};
use vish::io::WriteStr;

const SYS_EXIT: usize = 0;
const SYS_WRITE: usize = 1;
const SYS_FORK: usize = 8;
const SYS_EXEC: usize = 9;
const SYS_WAITPID: usize = 10;

const ENOENT: isize = 2;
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

fn syscall3(number: usize, a: usize, b: usize, c: usize) -> isize {
    unsafe { vibix_syscall3(number, a, b, c) }
}

fn raw_write(bytes: &[u8]) {
    let mut written = 0;
    while written < bytes.len() {
        let count = syscall3(SYS_WRITE, 1, bytes[written..].as_ptr() as usize, bytes.len() - written);
        if count <= 0 {
            break;
        }
        written += count as usize;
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

/// Starts programs with fork + exec and waits for exactly that child.
pub struct VibixLauncher;

impl Launcher for VibixLauncher {
    fn launch(&mut self, argv: &[String], env: &[String], writer: &mut dyn WriteStr) -> LaunchOutcome {
        let name = match argv.first() {
            Some(name) => name.as_str(),
            None => return LaunchOutcome::Exited(0),
        };
        let (c_argv, c_env) = match (CVector::new(argv), CVector::new(env)) {
            (Some(a), Some(e)) => (a, e),
            _ => {
                writer.write_str("vish: argument contains a NUL byte\r\n");
                return LaunchOutcome::Failed(CANNOT_EXECUTE_STATUS);
            }
        };
        let paths: Vec<Vec<u8>> = candidate_paths(name, env).iter().map(|p| c_string(p)).collect();
        let not_found = format!("{}: command not found\r\n", name);
        let cannot_execute = format!("{}: cannot execute\r\n", name);

        let pid = syscall3(SYS_FORK, 0, 0, 0);
        if pid < 0 {
            writer.write_str("vish: fork failed\r\n");
            return LaunchOutcome::Failed(CANNOT_EXECUTE_STATUS);
        }
        if pid == 0 {
            // Child: no allocation from here on.
            let mut all_missing = true;
            for path in &paths {
                let result = syscall3(SYS_EXEC, path.as_ptr() as usize, c_argv.as_ptr(), c_env.as_ptr());
                if result != -ENOENT {
                    all_missing = false;
                }
            }
            if all_missing {
                raw_write(not_found.as_bytes());
                child_exit(NOT_FOUND_STATUS);
            }
            raw_write(cannot_execute.as_bytes());
            child_exit(CANNOT_EXECUTE_STATUS);
        }

        loop {
            let mut status: u64 = 0;
            let result = syscall3(SYS_WAITPID, pid as usize, &mut status as *mut u64 as usize, 0);
            if result == pid {
                return LaunchOutcome::Exited((status & 0xff) as i32);
            }
            if result == 0 {
                // The child was still running; the kernel blocked us until it
                // exited and resumed with 0. Ask again to reap it.
                continue;
            }
            writer.write_str("vish: lost track of child process\r\n");
            return LaunchOutcome::Failed(CANNOT_EXECUTE_STATUS);
        }
    }
}
