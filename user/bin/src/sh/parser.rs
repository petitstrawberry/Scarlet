//! Command parser with tokenization and pipeline support
//!
//! This module provides a parser for shell commands that supports:
//! - Single and double quotes and backslash escapes, as POSIX sh reads them
//! - Pipe operators (|)
//! - I/O redirection (>, >>, <)
//! - Parameter expansion ($NAME, ${NAME}, $?, $$, $0), except in single
//!   quotes. Expanded values are not split into fields.
//! - Comments from a `#` that begins a word

#![allow(dead_code)]

extern crate scarlet_std as std;

use std::{string::String, vec::Vec};

/// Types of I/O redirection
#[derive(Debug, Clone, PartialEq)]
pub enum RedirectType {
    Output, // >
    Append, // >>
    Input,  // <
}

/// A single command with arguments and redirections
#[derive(Debug, Clone)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub redirects: Vec<(RedirectType, String)>,
}

impl Command {
    pub fn new(program: String) -> Self {
        Self {
            program,
            args: Vec::new(),
            redirects: Vec::new(),
        }
    }
}

/// A pipeline of commands connected by pipes
#[derive(Debug, Clone)]
pub struct Pipeline {
    pub commands: Vec<Command>,
    pub is_background: bool,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
            is_background: false,
        }
    }

    pub fn add_command(&mut self, command: Command) {
        self.commands.push(command);
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

/// Parse errors
#[derive(Debug, Clone, PartialEq)]
pub enum ParseError {
    EmptyInput,
    UnexpectedToken(String),
    UnclosedQuote,
    InvalidRedirect,
    EmptyPipeline,
}

/// Token types
#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Pipe,           // |
    RedirectOut,    // >
    RedirectAppend, // >>
    RedirectIn,     // <
    Background,     // &
}

/// Tokenize an input string into tokens, expanding parameters through
/// `variable` as the shell reads them.
fn tokenize(
    input: &str,
    variable: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<Token>, ParseError> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    // A word has begun, even if it is empty so far, as with "".
    let mut in_word = false;
    let mut chars = input.chars().peekable();

    fn finish(tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool) {
        if *in_word {
            tokens.push(Token::Word(core::mem::take(word)));
            *in_word = false;
        }
    }

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => finish(&mut tokens, &mut word, &mut in_word),
            '\\' => match chars.next() {
                // A backslash before a newline joins the lines.
                Some('\n') => {}
                Some(next) => {
                    word.push(next);
                    in_word = true;
                }
                None => {
                    word.push('\\');
                    in_word = true;
                }
            },
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(next) => word.push(next),
                        None => return Err(ParseError::UnclosedQuote),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        // In double quotes a backslash only escapes these.
                        Some('\\') => match chars.peek().copied() {
                            Some(next @ ('$' | '"' | '\\' | '`')) => {
                                word.push(next);
                                chars.next();
                            }
                            Some('\n') => {
                                chars.next();
                            }
                            _ => word.push('\\'),
                        },
                        Some('$') => expand(&mut chars, &mut word, variable),
                        Some(next) => word.push(next),
                        None => return Err(ParseError::UnclosedQuote),
                    }
                }
            }
            '$' => {
                // An unquoted expansion that yields nothing makes no word.
                let before = word.len();
                expand(&mut chars, &mut word, variable);
                in_word |= word.len() > before;
            }
            '#' if !in_word => break,
            '|' => {
                finish(&mut tokens, &mut word, &mut in_word);
                tokens.push(Token::Pipe);
            }
            '>' => {
                finish(&mut tokens, &mut word, &mut in_word);
                if chars.peek() == Some(&'>') {
                    chars.next();
                    tokens.push(Token::RedirectAppend);
                } else {
                    tokens.push(Token::RedirectOut);
                }
            }
            '<' => {
                finish(&mut tokens, &mut word, &mut in_word);
                tokens.push(Token::RedirectIn);
            }
            '&' => {
                finish(&mut tokens, &mut word, &mut in_word);
                tokens.push(Token::Background);
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
    }
    finish(&mut tokens, &mut word, &mut in_word);

    if tokens.is_empty() {
        return Err(ParseError::EmptyInput);
    }

    Ok(tokens)
}

/// Expand the parameter after a `$` into `word`: `${NAME}`, `$NAME`, `$?`,
/// `$$` or `$0`. A `$` that starts none of these stays as it is.
fn expand(
    chars: &mut core::iter::Peekable<core::str::Chars<'_>>,
    word: &mut String,
    variable: &dyn Fn(&str) -> Option<String>,
) {
    let mut name = String::new();
    match chars.peek().copied() {
        Some('{') => {
            chars.next();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '}' {
                    closed = true;
                    break;
                }
                name.push(next);
            }
            if !closed || name.is_empty() {
                word.push_str("${");
                word.push_str(&name);
                if closed {
                    word.push('}');
                }
                return;
            }
        }
        Some(special @ ('?' | '$' | '0')) => {
            chars.next();
            name.push(special);
        }
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            while let Some(&next) = chars.peek() {
                if !(next.is_ascii_alphanumeric() || next == '_') {
                    break;
                }
                name.push(next);
                chars.next();
            }
        }
        _ => {
            word.push('$');
            return;
        }
    }
    if let Some(value) = variable(&name) {
        word.push_str(&value);
    }
}

/// Parse tokens into a pipeline
fn parse_tokens(tokens: &[Token]) -> Result<Pipeline, ParseError> {
    let mut pipeline = Pipeline::new();
    let mut current_command: Option<Command> = None;
    let mut expect_redirect_target = false;
    let mut redirect_type: Option<RedirectType> = None;

    // Check if the last token is Background
    let has_background = tokens.last() == Some(&Token::Background);
    let tokens_to_process = if has_background {
        &tokens[..tokens.len() - 1]
    } else {
        tokens
    };

    for token in tokens_to_process {
        match token {
            Token::Word(word) => {
                if expect_redirect_target {
                    // This word is the target of a redirect
                    if let Some(cmd) = current_command.as_mut()
                        && let Some(rtype) = redirect_type.take()
                    {
                        cmd.redirects.push((rtype, word.clone()));
                    }
                    expect_redirect_target = false;
                } else if let Some(cmd) = current_command.as_mut() {
                    // Add argument to current command
                    cmd.args.push(word.clone());
                } else {
                    // Start a new command
                    let mut cmd = Command::new(word.clone());
                    cmd.args.push(word.clone()); // First arg is program name
                    current_command = Some(cmd);
                }
            }

            Token::Pipe => {
                if expect_redirect_target {
                    return Err(ParseError::UnexpectedToken(String::from("|")));
                }

                // End current command and add to pipeline
                if let Some(cmd) = current_command.take() {
                    if cmd.args.is_empty() {
                        return Err(ParseError::EmptyPipeline);
                    }
                    pipeline.add_command(cmd);
                } else {
                    return Err(ParseError::UnexpectedToken(String::from("|")));
                }
            }

            Token::RedirectOut => {
                if expect_redirect_target {
                    return Err(ParseError::UnexpectedToken(String::from(">")));
                }
                expect_redirect_target = true;
                redirect_type = Some(RedirectType::Output);
            }

            Token::RedirectAppend => {
                if expect_redirect_target {
                    return Err(ParseError::UnexpectedToken(String::from(">>")));
                }
                expect_redirect_target = true;
                redirect_type = Some(RedirectType::Append);
            }

            Token::RedirectIn => {
                if expect_redirect_target {
                    return Err(ParseError::UnexpectedToken(String::from("<")));
                }
                expect_redirect_target = true;
                redirect_type = Some(RedirectType::Input);
            }

            Token::Background => {
                // Should not reach here since we filtered it out
                return Err(ParseError::UnexpectedToken(String::from("&")));
            }
        }
    }

    // Check for incomplete redirect
    if expect_redirect_target {
        return Err(ParseError::InvalidRedirect);
    }

    // Add final command
    if let Some(cmd) = current_command {
        if cmd.args.is_empty() {
            return Err(ParseError::EmptyPipeline);
        }
        pipeline.add_command(cmd);
    }

    if pipeline.is_empty() {
        return Err(ParseError::EmptyPipeline);
    }

    // Set background flag
    pipeline.is_background = has_background;

    Ok(pipeline)
}

/// Parse a command line into a pipeline, expanding parameters through
/// `variable`.
pub fn parse_pipeline(
    input: &str,
    variable: &dyn Fn(&str) -> Option<String>,
) -> Result<Pipeline, ParseError> {
    parse_tokens(&tokenize(input, variable)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(input: &str) -> Vec<String> {
        let variable = |name: &str| match name {
            "?" => Some(String::from("7")),
            "HOME" => Some(String::from("/root")),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let pipeline = parse_pipeline(input, &variable).unwrap();
        assert_eq!(pipeline.commands.len(), 1);
        pipeline.commands[0].args.clone()
    }

    #[test]
    fn single_quotes_keep_everything_literal() {
        assert_eq!(
            words(r#"echo '{"a": "$HOME"}' '\n'"#),
            ["echo", r#"{"a": "$HOME"}"#, r"\n"]
        );
    }

    #[test]
    fn double_quotes_expand_and_escape_only_their_specials() {
        assert_eq!(
            words(r#"echo "$HOME \$x \"q\" \\ \n 'a b'""#),
            ["echo", r#"/root $x "q" \ \n 'a b'"#]
        );
    }

    #[test]
    fn unquoted_backslashes_escape_the_next_character() {
        assert_eq!(
            words(r#"echo a\ b \| \$HOME \"x"#),
            ["echo", "a b", "|", "$HOME", "\"x"]
        );
    }

    #[test]
    fn parameters_expand_in_place() {
        assert_eq!(
            words("echo status=$? ${HOME}/x $HOME. $UNSET $ a$"),
            ["echo", "status=7", "/root/x", "/root.", "$", "a$"]
        );
    }

    #[test]
    fn empty_quotes_make_a_word_and_empty_expansions_do_not() {
        assert_eq!(
            words(r#"printf "" '' $EMPTY "$EMPTY""#),
            ["printf", "", "", ""]
        );
    }

    #[test]
    fn operators_split_only_outside_quotes() {
        let variable = |_: &str| None;
        let pipeline = parse_pipeline("echo 'a|b' \"c>d\"|tr a A>out", &variable).unwrap();
        assert_eq!(pipeline.commands.len(), 2);
        assert_eq!(pipeline.commands[0].args, ["echo", "a|b", "c>d"]);
        assert_eq!(pipeline.commands[1].args, ["tr", "a", "A"]);
        assert_eq!(
            pipeline.commands[1].redirects,
            [(RedirectType::Output, String::from("out"))]
        );
    }

    #[test]
    fn comments_start_only_at_a_word() {
        assert_eq!(words("echo a#b # comment"), ["echo", "a#b"]);
    }

    #[test]
    fn unclosed_quotes_are_errors() {
        let variable = |_: &str| None;
        for input in ["echo 'a", "echo \"a", "echo \"a\\\""] {
            assert_eq!(
                parse_pipeline(input, &variable).unwrap_err(),
                ParseError::UnclosedQuote
            );
        }
    }
}
