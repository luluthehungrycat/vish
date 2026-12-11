//! Command-line parser — tokenization, quoting, pipes, redirections.
//!
//! Grammar (Phase 2):
//!   pipeline  := command ('|' command)*
//!   command   := word (redirect)* (word (redirect)*)*
//!   redirect  := ('>' | '>>' | '<' | '2>' | '2>>') word | '2>&1' | '>&2'
//!
//! Every stage of a pipeline must name a command: `| wc`, `echo |` and
//! `a || b` are syntax errors rather than silently dropped stages.
//!   word      := unquoted | single_quoted | double_quoted
//!
//! Single-quoted: literal, no escapes.
//! Double-quoted: escapes for \\\", \\$, \\`, \\\\, \\n, \\t, \\r.
//!
//! Parameters (`parse_line_with` only): `$NAME`, `${NAME}` and `$?` expand
//! outside single quotes. The result is never split into several words. An
//! unquoted word that consists only of expansions and expands to nothing is
//! dropped, as in POSIX shells (`echo $UNSET x` gets one argument); `""`
//! keeps an empty argument. A `$` not followed by a name, `?` or `{` stays
//! literal. `${` with a bad name or no `}` is a "bad substitution" error.

use alloc::vec::Vec;
use alloc::string::String;

// ── Types ────────────────────────────────────────────────────────────────

/// Kind of I/O redirection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RedirectKind {
    /// `< file`
    Input,
    /// `> file`
    Output,
    /// `>> file`
    Append,
    /// `2> file`
    StderrOutput,
    /// `2>> file`
    StderrAppend,
    /// `2>&1` — stderr goes where stdout currently goes. The target word
    /// holds the descriptor after `&` and must be `1`.
    StderrMerge,
    /// `>&2` — stdout goes where stderr currently goes. The target word must
    /// be `2`.
    StdoutMerge,
}

/// A single redirection directive.
#[derive(Debug, Clone)]
pub struct Redirect {
    pub kind: RedirectKind,
    pub target: String,
}

/// A single command with its arguments and redirections.
#[derive(Debug, Clone)]
pub struct SimpleCommand {
    pub argv: Vec<String>,
    pub redirects: Vec<Redirect>,
}

/// A pipeline of commands connected by pipes.
#[derive(Debug, Clone)]
pub struct Pipeline {
    pub commands: Vec<SimpleCommand>,
}

// ── Error type ───────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct ParseError {
    pub message: String,
    pub offset: usize,
}

// ── Tokenizer ────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Pipe,
    Redirect(RedirectKind),
    /// A word made only of expansions that expanded to nothing.
    Vanished,
    Newline,
    Eof,
}

/// Looks up a parameter by name (`?` for the last exit status).
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

struct Tokenizer<'a> {
    chars: Vec<char>,
    pos: usize,
    /// None: `$` is an ordinary character (plain `parse_line`).
    lookup: Option<Lookup<'a>>,
}

fn is_name_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_name_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

impl<'a> Tokenizer<'a> {
    fn new(input: &str, lookup: Option<Lookup<'a>>) -> Self {
        Tokenizer {
            chars: input.chars().collect(),
            pos: 0,
            lookup,
        }
    }

    /// At a `$`: expand a parameter into `word` and return true, or return
    /// false (nothing consumed) when the `$` is literal.
    fn expand(&mut self, word: &mut String) -> Result<bool, ParseError> {
        let lookup = match self.lookup {
            Some(lookup) => lookup,
            None => return Ok(false),
        };
        let start = self.pos;
        let name: String = match self.chars.get(start + 1).copied() {
            Some('?') => {
                self.pos += 2;
                "?".into()
            }
            Some('{') => {
                let mut end = start + 2;
                while end < self.chars.len() && self.chars[end] != '}' {
                    end += 1;
                }
                let name: String = self.chars[(start + 2).min(end)..end].iter().collect();
                let valid = end < self.chars.len()
                    && (name == "?"
                        || (name.starts_with(is_name_start) && name.chars().all(is_name_char)));
                if !valid {
                    return Err(ParseError { message: "bad substitution".into(), offset: start });
                }
                self.pos = end + 1;
                name
            }
            Some(c) if is_name_start(c) => {
                let mut end = start + 1;
                while end < self.chars.len() && is_name_char(self.chars[end]) {
                    end += 1;
                }
                self.pos = end;
                self.chars[start + 1..end].iter().collect()
            }
            _ => return Ok(false),
        };
        if let Some(value) = lookup(&name) {
            word.push_str(&value);
        }
        Ok(true)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        self.pos += 1;
        c
    }

    fn skip_whitespace(&mut self) {
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' {
                self.advance();
            } else {
                break;
            }
        }
    }

    /// Parse a word (unquoted, single-quoted, or double-quoted). None: the
    /// word was only expansions and they expanded to nothing.
    fn read_word(&mut self) -> Result<Option<String>, ParseError> {
        let mut word = String::new();
        // Quotes or a literal character: the word survives even when empty.
        let mut literal = false;

        loop {
            match self.peek() {
                None | Some('|') | Some('>') | Some('<') | Some(' ') | Some('\t') => {
                    break;
                }
                Some(c) => match c {
                    '$' if self.expand(&mut word)? => {}
                    '\'' => {
                        literal = true;
                        self.advance(); // consume opening '
                        loop {
                            match self.advance() {
                                None => {
                                    return Err(ParseError {
                                        message: "unterminated single quote".into(),
                                        offset: self.pos,
                                    });
                                }
                                Some('\'') => break,
                                Some(ch) => word.push(ch),
                            }
                        }
                    }
                    '"' => {
                        literal = true;
                        self.advance(); // consume opening "
                        loop {
                            if self.peek() == Some('$') && self.expand(&mut word)? {
                                continue;
                            }
                            match self.advance() {
                                None => {
                                    return Err(ParseError {
                                        message: "unterminated double quote".into(),
                                        offset: self.pos,
                                    });
                                }
                                Some('"') => break,
                                Some('\\') => {
                                    // Escape sequence inside double quotes
                                    match self.advance() {
                                        None => {
                                            return Err(ParseError {
                                                message:
                                                    "unterminated escape in double quote"
                                                        .into(),
                                                offset: self.pos,
                                            });
                                        }
                                        Some('"') => word.push('"'),
                                        Some('\\') => word.push('\\'),
                                        Some('$') => word.push('$'),
                                        Some('`') => word.push('`'),
                                        Some('n') => word.push('\n'),
                                        Some('t') => word.push('\t'),
                                        Some('r') => word.push('\r'),
                                        Some(ch) => {
                                            // POSIX: invalid escape → literal
                                            word.push('\\');
                                            word.push(ch);
                                        }
                                    }
                                }
                                Some(ch) => word.push(ch),
                            }
                        }
                    }
                    '\\' => {
                        // Outside quotes: backslash escapes next character
                        literal = true;
                        self.advance();
                        match self.advance() {
                            None => {
                                return Err(ParseError {
                                    message: "trailing backslash".into(),
                                    offset: self.pos,
                                });
                            }
                            Some(ch) => word.push(ch),
                        }
                    }
                    _ => {
                        literal = true;
                        self.advance();
                        word.push(c);
                    }
                },
            }
        }

        Ok(if literal || !word.is_empty() { Some(word) } else { None })
    }

    fn word_token(&mut self) -> Result<Token, ParseError> {
        Ok(match self.read_word()? {
            Some(word) => Token::Word(word),
            None => Token::Vanished,
        })
    }

    fn next_token(&mut self) -> Result<Token, ParseError> {
        self.skip_whitespace();

        match self.peek() {
            None => Ok(Token::Eof),
            Some(c) => match c {
                '|' => {
                    self.advance();
                    Ok(Token::Pipe)
                }
                '>' => {
                    self.advance();
                    if self.peek() == Some('>') {
                        self.advance();
                        Ok(Token::Redirect(RedirectKind::Append))
                    } else if self.peek() == Some('&') {
                        self.advance();
                        // `>&N`: the descriptor number is consumed by the
                        // parser as the target word (normally "2").
                        Ok(Token::Redirect(RedirectKind::StdoutMerge))
                    } else {
                        Ok(Token::Redirect(RedirectKind::Output))
                    }
                }
                '<' => {
                    self.advance();
                    Ok(Token::Redirect(RedirectKind::Input))
                }
                '2' => {
                    // Check for 2> or 2>>
                    if self.pos + 1 < self.chars.len() && self.chars[self.pos + 1] == '>' {
                        self.advance(); // consume '2'
                        self.advance(); // consume '>'
                        if self.peek() == Some('>') {
                            self.advance();
                            Ok(Token::Redirect(RedirectKind::StderrAppend))
                } else if self.peek() == Some('&') {
                        self.advance();
                        // Next token (fd number or filename) is
                        // consumed by the parser as a word target.
                        Ok(Token::Redirect(RedirectKind::StderrMerge))
                        } else {
                            Ok(Token::Redirect(RedirectKind::StderrOutput))
                        }
                    } else {
                        // Not a redirect, read as word
                        self.word_token()
                    }
                }
                '#' => {
                    // Comment — consume until end of line
                    while let Some(ch) = self.advance() {
                        if ch == '\n' {
                            break;
                        }
                    }
                    Ok(Token::Newline)
                }
                _ => self.word_token(),
            },
        }
    }
}

// ── Public API ───────────────────────────────────────────────────────────

/// Parse a command line into a pipeline of commands (with redirections).
/// `$` is literal; see `parse_line_with` for expansion.
pub fn parse_line(input: &str) -> Result<Pipeline, ParseError> {
    parse(Tokenizer::new(input, None))
}

/// Parse a command line, expanding `$NAME`, `${NAME}` and `$?` through
/// `lookup` (an unset name expands to nothing).
pub fn parse_line_with(input: &str, lookup: Lookup<'_>) -> Result<Pipeline, ParseError> {
    parse(Tokenizer::new(input, Some(lookup)))
}

fn parse(mut tok: Tokenizer<'_>) -> Result<Pipeline, ParseError> {
    let mut pipeline = Pipeline {
        commands: Vec::new(),
    };

    loop {
        let mut argv = Vec::new();
        let mut redirects = Vec::new();

        // Read tokens for one command. A command ends at pipe, newline, or EOF.
        let is_pipe = loop {
            match tok.next_token()? {
                Token::Word(w) => argv.push(w),
                Token::Vanished => {}
                Token::Redirect(kind) => {
                    let target = match tok.next_token()? {
                        Token::Word(t) => t,
                        Token::Vanished => {
                            return Err(ParseError {
                                message: "ambiguous redirect".into(),
                                offset: tok.pos,
                            });
                        }
                        _ => {
                            return Err(ParseError {
                                message: "expected filename after redirect".into(),
                                offset: tok.pos,
                            });
                        }
                    };
                    redirects.push(Redirect { kind, target });
                }
                Token::Pipe => {
                    if argv.is_empty() {
                        return Err(ParseError {
                            message: "syntax error: missing command before `|`".into(),
                            offset: tok.pos,
                        });
                    }
                    pipeline
                        .commands
                        .push(SimpleCommand { argv, redirects });
                    break true;
                }
                Token::Newline | Token::Eof => {
                    if argv.is_empty() && !pipeline.commands.is_empty() {
                        return Err(ParseError {
                            message: "syntax error: missing command after `|`".into(),
                            offset: tok.pos,
                        });
                    }
                    if !argv.is_empty() || !redirects.is_empty() {
                        pipeline
                            .commands
                            .push(SimpleCommand { argv, redirects });
                    }
                    break false;
                }
            }
        };

        // If this was a pipe, there might be more commands after.
        // If EOF/newline, we're done.
        if !is_pipe {
            break;
        }
    }

    // If nothing parsed, return an empty pipeline with one empty command
    if pipeline.commands.is_empty() {
        pipeline.commands.push(SimpleCommand {
            argv: Vec::new(),
            redirects: Vec::new(),
        });
    }

    Ok(pipeline)
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty() {
        let p = parse_line("").unwrap();
        assert_eq!(p.commands.len(), 1);
        assert!(p.commands[0].argv.is_empty());
    }

    #[test]
    fn test_whitespace() {
        let p = parse_line("   ").unwrap();
        assert_eq!(p.commands.len(), 1);
        assert!(p.commands[0].argv.is_empty());
    }

    #[test]
    fn test_simple() {
        let p = parse_line("echo hello world").unwrap();
        assert_eq!(p.commands.len(), 1);
        assert_eq!(p.commands[0].argv, vec!["echo", "hello", "world"]);
    }

    #[test]
    fn test_single_quotes() {
        let p = parse_line("echo 'hello world'").unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_double_quotes() {
        let p = parse_line(r#"echo "hello world""#).unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_double_quote_escapes() {
        let p = parse_line(r#"echo "tab\there""#).unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "tab\there"]);
    }

    #[test]
    fn test_pipe() {
        let p = parse_line("echo hi | cat").unwrap();
        assert_eq!(p.commands.len(), 2);
        assert_eq!(p.commands[0].argv, vec!["echo", "hi"]);
        assert_eq!(p.commands[1].argv, vec!["cat"]);
    }

    #[test]
    fn test_output_redirect() {
        let p = parse_line("echo hi > out.txt").unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "hi"]);
        assert_eq!(p.commands[0].redirects.len(), 1);
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::Output);
        assert_eq!(p.commands[0].redirects[0].target, "out.txt");
    }

    #[test]
    fn test_append_redirect() {
        let p = parse_line("echo hi >> out.txt").unwrap();
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::Append);
    }

    #[test]
    fn test_input_redirect() {
        let p = parse_line("cat < in.txt").unwrap();
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::Input);
        assert_eq!(p.commands[0].redirects[0].target, "in.txt");
    }

    #[test]
    fn test_stderr_redirect() {
        let p = parse_line("cmd 2> err.txt").unwrap();
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::StderrOutput);
    }

    #[test]
    fn test_stderr_merge() {
        let p = parse_line("cmd 2>&1").unwrap();
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::StderrMerge);
    }

    #[test]
    fn test_backslash_escape() {
        let p = parse_line(r"echo hello\ world").unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "hello world"]);
    }

    #[test]
    fn test_unterminated_single_quote() {
        let result = parse_line("echo 'unfinished");
        assert!(result.is_err());
    }

    #[test]
    fn test_unterminated_double_quote() {
        let result = parse_line(r#"echo "unfinished"#);
        assert!(result.is_err());
    }

    #[test]
    fn test_stdout_merge_is_distinct_from_stderr_merge() {
        let p = parse_line("echo oops >&2").unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "oops"]);
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::StdoutMerge);
        assert_eq!(p.commands[0].redirects[0].target, "2");
        let p = parse_line("cmd 2>&1").unwrap();
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::StderrMerge);
        assert_eq!(p.commands[0].redirects[0].target, "1");
    }

    #[test]
    fn test_three_stage_pipeline_with_redirects() {
        let p = parse_line("cat < in | wc -l 2>&1 | head -n 1 >> out").unwrap();
        assert_eq!(p.commands.len(), 3);
        assert_eq!(p.commands[0].redirects[0].kind, RedirectKind::Input);
        assert_eq!(p.commands[1].argv, vec!["wc", "-l"]);
        assert_eq!(p.commands[2].redirects[0].kind, RedirectKind::Append);
        assert_eq!(p.commands[2].redirects[0].target, "out");
    }

    #[test]
    fn test_empty_pipeline_stages_are_syntax_errors() {
        for line in ["| wc", "echo a |", "echo a | | wc", "a || b", "> out | wc"] {
            let error = parse_line(line).err().unwrap_or_else(|| panic!("{line} parsed"));
            assert!(error.message.starts_with("syntax error"), "{line}: {}", error.message);
        }
    }

    #[test]
    fn test_comment() {
        let p = parse_line("echo hi # this is a comment").unwrap();
        assert_eq!(p.commands[0].argv, vec!["echo", "hi"]);
    }

    fn vars(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home/user".into()),
            "TWO" => Some("a b".into()),
            "EMPTY" => Some(String::new()),
            "?" => Some("1".into()),
            _ => None,
        }
    }

    fn argv_with(line: &str) -> Vec<String> {
        parse_line_with(line, &vars).unwrap().commands[0].argv.clone()
    }

    #[test]
    fn test_expansion_forms() {
        assert_eq!(argv_with("echo $HOME ${HOME}/x $? ${?}"), vec!["echo", "/home/user", "/home/user/x", "1", "1"]);
        assert_eq!(argv_with("echo \"$HOME\" pre$HOME"), vec!["echo", "/home/user", "pre/home/user"]);
    }

    #[test]
    fn test_expansion_is_not_split_or_reparsed() {
        // One word, and a value with `|` or `>` would stay text as well.
        assert_eq!(argv_with("echo $TWO"), vec!["echo", "a b"]);
    }

    #[test]
    fn test_quoting_stops_expansion() {
        assert_eq!(argv_with("echo '$HOME' \\$HOME \"\\$HOME\""), vec!["echo", "$HOME", "$HOME", "$HOME"]);
    }

    #[test]
    fn test_lone_dollar_is_literal() {
        assert_eq!(argv_with("echo $ a$ $1 $-"), vec!["echo", "$", "a$", "$1", "$-"]);
    }

    #[test]
    fn test_empty_expansions_vanish_unless_quoted() {
        assert_eq!(argv_with("echo $UNSET $EMPTY x"), vec!["echo", "x"]);
        assert_eq!(argv_with("echo \"$UNSET\" x"), vec!["echo", "", "x"]);
        assert_eq!(argv_with("echo ''"), vec!["echo", ""]);
    }

    #[test]
    fn test_bad_substitution_and_ambiguous_redirect() {
        for line in ["echo ${", "echo ${HOME", "echo ${1x}", "echo ${}", "echo ${A-B}"] {
            let error = parse_line_with(line, &vars).err().unwrap_or_else(|| panic!("{line} parsed"));
            assert_eq!(error.message, "bad substitution", "{line}");
        }
        let error = parse_line_with("echo hi > $UNSET", &vars).err().unwrap();
        assert_eq!(error.message, "ambiguous redirect");
    }

    #[test]
    fn test_plain_parse_keeps_dollar() {
        assert_eq!(parse_line("echo $HOME ${").unwrap().commands[0].argv, vec!["echo", "$HOME", "${"]);
    }
}
