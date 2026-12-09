#![no_std]
#![no_main]

extern crate alloc;

#[path = "../vibix/allocator.rs"]
mod allocator;
#[path = "../vibix/process.rs"]
mod process;
#[path = "../vibix/runtime.rs"]
mod runtime;

use alloc::string::String;
use alloc::vec::Vec;
use vish::exec;
use vish::io::WriteStr;
use vish::parse;
use vish::readline::{self, History};

#[global_allocator]
static ALLOCATOR: allocator::BrkAllocator = allocator::BrkAllocator;

core::arch::global_asm!(
    ".section .text._start,\"ax\"",
    ".global _start",
    "_start:",
    // VIBIX exec passes argc in rdi, argv in rsi and envp in rdx (and the
    // same values on the stack). Keep the registers for vibix_main.
    "and rsp, -16",
    "call vibix_main",
    "ud2",
);

/// Copy the NULL-terminated `envp` array handed over by exec.
///
/// # Safety
/// `envp` must be null or point to a NULL-terminated array of pointers to
/// NUL-terminated strings, as the VIBIX exec ABI guarantees.
unsafe fn read_envp(envp: *const *const u8) -> Vec<String> {
    let mut env = Vec::new();
    if envp.is_null() {
        return env;
    }
    let mut index = 0;
    loop {
        let entry = *envp.add(index);
        if entry.is_null() {
            break;
        }
        let mut len = 0;
        while *entry.add(len) != 0 {
            len += 1;
        }
        let bytes = core::slice::from_raw_parts(entry, len);
        if let Ok(text) = core::str::from_utf8(bytes) {
            if text.contains('=') {
                env.push(String::from(text));
            }
        }
        index += 1;
    }
    env
}

#[no_mangle]
extern "C" fn vibix_main(_argc: usize, _argv: *const *const u8, envp: *const *const u8) -> ! {
    let mut reader = runtime::VibixReader;
    let mut writer = runtime::VibixWriter;
    writer.write_str("vish -- VIBIX SHell\r\n\r\n");
    let mut history = History::new(4);
    let mut env: Vec<String> = unsafe { read_envp(envp) };
    let mut launcher = process::VibixLauncher;

    loop {
        writer.write_str(readline::PROMPT);
        // The VIBIX TTY is canonical: it echoes and edits the line itself,
        // so the shell reads cooked lines and does not echo a second time.
        let line = match readline::read_cooked_line(&mut reader) {
            Ok(line) => line,
            Err(()) => {
                // Ctrl-D on an empty line: leave like other shells; VIBIT
                // starts a new shell.
                writer.write_str("\r\n");
                runtime::syscall_exit(0)
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        history.add(line.clone());
        let pipeline = match parse::parse_line(trimmed) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                writer.write_str("parse error: ");
                writer.write_str(&error.message);
                writer.write_str("\r\n");
                continue;
            }
        };
        let result = exec::execute_with(&pipeline, &mut env, &history, &mut writer, Some(&mut launcher));
        if result.should_exit { runtime::syscall_exit(result.exit_code); }
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    runtime::syscall_exit(101)
}
