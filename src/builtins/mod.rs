//! Built-in command dispatcher.
//!
//! Each builtin is a module with a function matching the signature:
//!   `fn(args: &[String], env: &mut Vec<String>, writer: &mut dyn WriteStr) -> i32`

use alloc::vec::Vec;
use alloc::string::String;
use crate::io::WriteStr;

pub enum BuiltinResult {
    /// Command handled normally (exit code).
    Handled(i32),
    /// Exit the shell with this code.
    Exit(i32),
    /// Not a builtin.
    NotFound,
}

mod echo;
mod cat;
mod printenv;
mod clear;
mod true_false;
mod exit_builtin;
mod help;
pub(crate) mod history_builtin;
mod cd;
pub(crate) mod export;

/// Look up and execute a builtin command.
///
/// Returns `NotFound` if `name` is not a known builtin.
pub fn dispatch(
    name: &str,
    args: &[String],
    env: &mut Vec<String>,
    writer: &mut dyn WriteStr,
) -> BuiltinResult {
    match name {
        "echo" => BuiltinResult::Handled(echo::echo(args, writer)),
        "cat" => BuiltinResult::Handled(cat::cat(args, writer)),
        "printenv" => BuiltinResult::Handled(printenv::printenv(args, env, writer)),
        "clear" => BuiltinResult::Handled(clear::clear(writer)),
        "true" => BuiltinResult::Handled(true_false::true_cmd()),
        "false" => BuiltinResult::Handled(true_false::false_cmd()),
        "exit" => exit_builtin::exit(args, writer),
        "help" => BuiltinResult::Handled(help::help(writer)),
        "history" => BuiltinResult::Handled(history_builtin::history(writer)),
        "cd" => BuiltinResult::Handled(cd::cd(args, env, writer)),
        "export" => BuiltinResult::Handled(export::export(args, env, writer)),
        #[cfg(feature = "baremetal")]
        "poweroff" => request_init_action(args, POWEROFF_REQUEST_STATUS, "poweroff", writer),
        #[cfg(feature = "baremetal")]
        "reboot" => request_init_action(args, REBOOT_REQUEST_STATUS, "reboot", writer),
        _ => BuiltinResult::NotFound,
    }
}

/// Shell exit status that asks VIBIT (PID 1) to power the machine off.
///
/// VIBIX processes have isolated address spaces, so the shell cannot set a
/// flag in init's memory. The exit status of the shell service is the one
/// value the kernel carries from the shell to PID 1 (through `waitpid`), so
/// the shutdown request travels there. Keep in sync with VIBIT's
/// `SHELL_STATUS_POWEROFF`.
pub const POWEROFF_REQUEST_STATUS: i32 = 250;

/// Shell exit status that asks VIBIT (PID 1) to reboot the machine.
/// Keep in sync with VIBIT's `SHELL_STATUS_REBOOT`.
pub const REBOOT_REQUEST_STATUS: i32 = 251;

#[cfg(feature = "baremetal")]
fn request_init_action(
    args: &[String],
    status: i32,
    name: &str,
    writer: &mut dyn WriteStr,
) -> BuiltinResult {
    if !args.is_empty() {
        writer.write_str(name);
        writer.write_str(": takes no arguments\r\n");
        return BuiltinResult::Handled(2);
    }
    writer.write_str("vish: asking init to ");
    writer.write_str(name);
    writer.write_str("\r\n");
    BuiltinResult::Exit(status)
}

/// Commands the shell itself must run because they change shell state or
/// control the shell process.
///
/// When the platform can start programs, every other name is looked up as an
/// external program, including `echo`, `true`, `false` and `printenv`. `cat` is
/// kept in-process until GVIBU ships a VIBIX `cat`.
pub fn is_shell_builtin(name: &str) -> bool {
    matches!(
        name,
        "cd" | "exit" | "export" | "help" | "history" | "clear" | "cat" | "poweroff" | "reboot"
    )
}

/// Names of all builtins, in display order.
pub const BUILTIN_NAMES: &[&str] = &[
    "cat",
    "cd",
    "clear",
    "echo",
    "exit",
    "export",
    "false",
    "help",
    "history",
    "printenv",
    "true",
];
