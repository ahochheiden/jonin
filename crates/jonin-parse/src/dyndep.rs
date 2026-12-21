use std::fs;
use std::path::Path;

use jonin_graph::{EvalArena, EvalSpan, TokenKind};

use crate::lexer::{Lexer, ParseError, Token};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DyndepEntry {
    pub outputs: Vec<String>,
    pub implicit_outputs: Vec<String>,
    pub implicit_inputs: Vec<String>,
    pub restat: bool,
}

/// Parse a Ninja `dyndep` file from disk.
pub fn parse_dyndep_file(path: &Path) -> Result<Vec<DyndepEntry>, ParseError> {
    let bytes = fs::read(path).map_err(|err| ParseError {
        filename: path.display().to_string(),
        line: 1,
        col: 1,
        message: format!("failed to read dyndep file: {err}"),
    })?;
    parse_dyndep_bytes(&path.display().to_string(), &bytes)
}

/// Parse a Ninja `dyndep` manifest (version 1).
pub fn parse_dyndep_bytes(filename: &str, bytes: &[u8]) -> Result<Vec<DyndepEntry>, ParseError> {
    let mut lex = Lexer::new(filename, bytes);
    let mut evals = EvalArena::default();
    let mut saw_version = false;
    let mut entries = Vec::new();

    loop {
        let tok = lex.read_token()?;
        match tok {
            Token::Eof => break,
            Token::Newline => {}
            Token::Ident => {
                lex.unread_token();
                let Some(name) = lex.read_ident()? else {
                    return Err(lex.error("expected identifier"));
                };
                if name != "ninja_dyndep_version" {
                    return Err(lex.error(format!("unexpected variable '{name}' in dyndep file")));
                }
                if saw_version {
                    return Err(lex.error("duplicate 'ninja_dyndep_version'"));
                }
                if lex.read_token()? != Token::Equals {
                    return Err(lex.error("expected '=' after ninja_dyndep_version"));
                }
                let span = lex.read_var_value(&mut evals)?;
                let val = eval_literal_only(&evals, span, &lex)?;
                let trimmed = val.trim();
                let major = trimmed
                    .split('.')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok());
                if major != Some(1) {
                    return Err(lex.error(format!("unsupported ninja_dyndep_version '{trimmed}'")));
                }
                saw_version = true;
            }
            Token::Build => {
                if !saw_version {
                    return Err(lex.error("expected 'ninja_dyndep_version = ...' first"));
                }
                entries.push(parse_dyndep_build(&mut lex, &mut evals)?);
            }
            _ => {
                return Err(lex.error("unexpected token in dyndep file"));
            }
        }
    }

    if !saw_version {
        return Err(lex.error("missing 'ninja_dyndep_version'"));
    }

    Ok(entries)
}

fn parse_dyndep_build(
    lex: &mut Lexer<'_>,
    evals: &mut EvalArena,
) -> Result<DyndepEntry, ParseError> {
    let mut outputs = Vec::new();
    let mut implicit_outputs = Vec::new();
    let mut in_implicit_outs = false;

    loop {
        if let Some(span) = lex.read_path(evals)? {
            let path = eval_literal_only(evals, span, lex)?;
            if in_implicit_outs {
                implicit_outputs.push(path);
            } else {
                outputs.push(path);
            }
            continue;
        }
        match lex.read_token()? {
            Token::Pipe if !in_implicit_outs => in_implicit_outs = true,
            Token::Colon => break,
            _ => return Err(lex.error("expected output path, '|', or ':' in dyndep build")),
        }
    }

    if outputs.is_empty() {
        return Err(lex.error("dyndep build statement requires an explicit output"));
    }

    let Some(rule) = lex.read_ident()? else {
        return Err(lex.error("expected rule 'dyndep'"));
    };
    if rule != "dyndep" {
        return Err(lex.error("dyndep build statement must use rule 'dyndep'"));
    }

    if lex.read_path(evals)?.is_some() {
        return Err(lex.error("explicit inputs are not allowed in dyndep files"));
    }

    let mut implicit_inputs = Vec::new();
    match lex.read_token()? {
        Token::Newline | Token::Eof => {}
        Token::Pipe => {
            while let Some(span) = lex.read_path(evals)? {
                implicit_inputs.push(eval_literal_only(evals, span, lex)?);
            }
            match lex.read_token()? {
                Token::Newline | Token::Eof => {}
                Token::Pipe2 => {
                    return Err(lex.error("order only inputs are not allowed in dyndep files"));
                }
                _ => return Err(lex.error("expected newline after dyndep implicit inputs")),
            }
        }
        Token::Pipe2 => {
            return Err(lex.error("order only inputs are not allowed in dyndep files"));
        }
        _ => return Err(lex.error("expected '|' or newline after 'dyndep'")),
    }

    let mut restat = false;
    while lex.peek_token(Token::Indent)? {
        if lex.peek_token(Token::Newline)? || lex.peek_token(Token::Eof)? {
            continue;
        }
        let Some(var) = lex.read_ident()? else {
            return Err(lex.error("expected binding name in dyndep"));
        };
        if var != "restat" {
            return Err(lex.error(format!("unexpected dyndep binding '{var}'")));
        }
        if lex.read_token()? != Token::Equals {
            return Err(lex.error("expected '=' after restat"));
        }
        let span = lex.read_var_value(evals)?;
        let val = eval_literal_only(evals, span, lex)?;
        restat = !val.trim().is_empty() && val.trim() != "0";
    }

    Ok(DyndepEntry {
        outputs,
        implicit_outputs,
        implicit_inputs,
        restat,
    })
}

fn eval_literal_only(
    evals: &EvalArena,
    span: EvalSpan,
    lex: &Lexer<'_>,
) -> Result<String, ParseError> {
    let mut out = String::new();
    for (kind, text) in evals.tokens(span) {
        match kind {
            TokenKind::Literal => out.push_str(text),
            TokenKind::Variable => {
                return Err(lex.error("variable expansion is not allowed in dyndep files"));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dyndep_valid_entries() {
        let input = "\
ninja_dyndep_version = 1
build foo.o | foo.pcm: dyndep | mod_a.pcm mod_b.pcm
  restat = 1
build bar.o: dyndep
";
        let entries = parse_dyndep_bytes("test.dd", input.as_bytes()).expect("parse dyndep");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            DyndepEntry {
                outputs: vec![String::from("foo.o")],
                implicit_outputs: vec![String::from("foo.pcm")],
                implicit_inputs: vec![String::from("mod_a.pcm"), String::from("mod_b.pcm")],
                restat: true,
            }
        );
        assert_eq!(
            entries[1],
            DyndepEntry {
                outputs: vec![String::from("bar.o")],
                implicit_outputs: Vec::new(),
                implicit_inputs: Vec::new(),
                restat: false,
            }
        );
    }

    #[test]
    fn parse_dyndep_error_paths() {
        assert!(parse_dyndep_bytes("a.dd", b"build a: dyndep\n")
            .expect_err("missing version")
            .message
            .contains("ninja_dyndep_version"));
        assert!(parse_dyndep_bytes("a.dd", b"ninja_dyndep_version = 2\n")
            .expect_err("bad version")
            .message
            .contains("unsupported ninja_dyndep_version"));
        assert!(
            parse_dyndep_bytes("a.dd", b"ninja_dyndep_version = 1\nbuild a: cc\n")
                .expect_err("bad rule")
                .message
                .contains("rule 'dyndep'")
        );
        assert!(parse_dyndep_bytes(
            "a.dd",
            b"ninja_dyndep_version = 1\nbuild a: dyndep explicit.c\n"
        )
        .expect_err("explicit input")
        .message
        .contains("explicit inputs"));
        assert!(parse_dyndep_bytes(
            "a.dd",
            b"ninja_dyndep_version = 1\nbuild a: dyndep\n  foo = 1\n"
        )
        .expect_err("bad binding")
        .message
        .contains("unexpected dyndep binding"));
    }
}
