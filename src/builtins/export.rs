//! export — add or replace `NAME=value` entries in the shell environment.
//!
//! vish has no separate shell-variable table yet, so every assignment is
//! exported to commands the shell starts. `export NAME` without `=` is
//! accepted and leaves the environment unchanged.

use alloc::string::String;
use alloc::vec::Vec;
use crate::io::WriteStr;

/// Return true when `name` is a portable environment variable name.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Set `name` to `value`, replacing an existing entry in place.
pub fn set_var(env: &mut Vec<String>, name: &str, value: &str) {
    let mut entry = String::with_capacity(name.len() + 1 + value.len());
    entry.push_str(name);
    entry.push('=');
    entry.push_str(value);
    for existing in env.iter_mut() {
        if existing.split_once('=').map(|(key, _)| key) == Some(name) {
            *existing = entry;
            return;
        }
    }
    env.push(entry);
}

pub fn export(args: &[String], env: &mut Vec<String>, writer: &mut dyn WriteStr) -> i32 {
    if args.is_empty() {
        for entry in env.iter() {
            writer.write_str("export ");
            writer.write_str(entry);
            writer.write_str("\r\n");
        }
        return 0;
    }
    let mut status = 0;
    for arg in args {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        if !valid_name(name) {
            writer.write_str("export: not a valid identifier: ");
            writer.write_str(name);
            writer.write_str("\r\n");
            status = 1;
            continue;
        }
        if let Some(value) = value {
            set_var(env, name, value);
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::StringWriter;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| String::from(*s)).collect()
    }

    #[test]
    fn export_adds_and_replaces_entries() {
        let mut env = strings(&["PATH=/bin", "A=1"]);
        let mut w = StringWriter::new();
        assert_eq!(export(&strings(&["A=two words", "B="]), &mut env, &mut w), 0);
        assert_eq!(env, strings(&["PATH=/bin", "A=two words", "B="]));
    }

    #[test]
    fn export_keeps_equals_signs_in_value() {
        let mut env = Vec::new();
        let mut w = StringWriter::new();
        assert_eq!(export(&strings(&["X=a=b"]), &mut env, &mut w), 0);
        assert_eq!(env, strings(&["X=a=b"]));
    }

    #[test]
    fn export_rejects_invalid_names_without_changing_env() {
        let mut env = Vec::new();
        let mut w = StringWriter::new();
        assert_eq!(export(&strings(&["1X=y", "=z", "A-B=c"]), &mut env, &mut w), 1);
        assert!(env.is_empty());
        assert!(w.buf.contains("not a valid identifier"));
    }

    #[test]
    fn export_without_assignment_is_accepted() {
        let mut env = Vec::new();
        let mut w = StringWriter::new();
        assert_eq!(export(&strings(&["NAME"]), &mut env, &mut w), 0);
        assert!(env.is_empty());
    }
}
