use std::fmt;

use jonin_graph::{EvalArena, EvalSpan};
use memchr::{memchr, memchr3};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub filename: String,
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.filename.is_empty() {
            write!(f, "line {}, col {}: {}", self.line, self.col, self.message)
        } else {
            write!(
                f,
                "{}:{}:{}: {}",
                self.filename, self.line, self.col, self.message
            )
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    Build,
    Pool,
    Rule,
    Default,
    Include,
    Subninja,
    Ident,
    Colon,
    Equals,
    Pipe,
    Pipe2,
    PipeAt,
    Newline,
    Indent,
    Eof,
}

pub struct Lexer<'a> {
    filename: &'a str,
    input: &'a [u8],
    pos: usize,
    last_token_start: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(filename: &'a str, input: &'a [u8]) -> Self {
        Self {
            filename,
            input,
            pos: 0,
            last_token_start: 0,
        }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn is_eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    pub fn error_at(&self, offset: usize, message: impl Into<String>) -> ParseError {
        let clamped = offset.min(self.input.len());
        let prefix = &self.input[..clamped];
        let mut line = 1usize;
        let mut last_nl = 0usize;
        let mut cursor = 0usize;
        while let Some(rel) = memchr(b'\n', &prefix[cursor..]) {
            line += 1;
            cursor += rel + 1;
            last_nl = cursor;
        }
        let col = clamped - last_nl + 1;
        ParseError {
            filename: self.filename.to_owned(),
            line,
            col,
            message: message.into(),
        }
    }

    pub fn error(&self, message: impl Into<String>) -> ParseError {
        self.error_at(self.last_token_start, message)
    }

    pub fn unread_token(&mut self) {
        self.pos = self.last_token_start;
    }

    pub fn peek_token(&mut self, expected: Token) -> Result<bool, ParseError> {
        let tok = self.read_token()?;
        if tok == expected {
            Ok(true)
        } else {
            self.unread_token();
            Ok(false)
        }
    }

    pub fn read_token(&mut self) -> Result<Token, ParseError> {
        loop {
            self.last_token_start = self.pos;
            if self.pos >= self.input.len() {
                return Ok(Token::Eof);
            }
            let b = self.input[self.pos];
            match b {
                b'#' => {
                    self.skip_comment();
                }
                b' ' => {
                    let at_line_start = self.pos == 0 || self.input[self.pos - 1] == b'\n';
                    self.skip_spaces();
                    if self.pos < self.input.len() && self.input[self.pos] == b'#' {
                        self.skip_comment();
                        continue;
                    }
                    if self.pos < self.input.len()
                        && (self.input[self.pos] == b'\n' || self.input[self.pos] == b'\r')
                    {
                        continue;
                    }
                    if at_line_start {
                        return Ok(Token::Indent);
                    }
                }
                b'\t' => {
                    return Err(self.error("tabs are not allowed, use spaces"));
                }
                b'\r' => {
                    if self.pos + 1 < self.input.len() && self.input[self.pos + 1] == b'\n' {
                        self.pos += 2;
                        return Ok(Token::Newline);
                    }
                    return Err(self.error("unexpected carriage return"));
                }
                b'\n' => {
                    self.pos += 1;
                    return Ok(Token::Newline);
                }
                b':' => {
                    self.pos += 1;
                    return Ok(Token::Colon);
                }
                b'=' => {
                    self.pos += 1;
                    return Ok(Token::Equals);
                }
                b'|' => {
                    if self.pos + 1 < self.input.len() {
                        match self.input[self.pos + 1] {
                            b'|' => {
                                self.pos += 2;
                                return Ok(Token::Pipe2);
                            }
                            b'@' => {
                                self.pos += 2;
                                return Ok(Token::PipeAt);
                            }
                            _ => {}
                        }
                    }
                    self.pos += 1;
                    return Ok(Token::Pipe);
                }
                b'$' if self.try_skip_line_continuation() => {}
                _ if is_ident_byte(b) => {
                    let start = self.pos;
                    self.pos += 1;
                    while self.pos < self.input.len() && is_ident_byte(self.input[self.pos]) {
                        self.pos += 1;
                    }
                    let word = &self.input[start..self.pos];
                    let tok = match word {
                        b"build" => Token::Build,
                        b"pool" => Token::Pool,
                        b"rule" => Token::Rule,
                        b"default" => Token::Default,
                        b"include" => Token::Include,
                        b"subninja" => Token::Subninja,
                        _ => Token::Ident,
                    };
                    return Ok(tok);
                }
                _ => {
                    return Err(self.error(format!("unexpected character '{}'", b as char)));
                }
            }
        }
    }

    pub fn read_ident(&mut self) -> Result<Option<&'a str>, ParseError> {
        self.skip_spaces_and_continuations();
        self.last_token_start = self.pos;
        if self.pos >= self.input.len() || !is_ident_byte(self.input[self.pos]) {
            return Ok(None);
        }
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.input.len() && is_ident_byte(self.input[self.pos]) {
            self.pos += 1;
        }
        let ident = std::str::from_utf8(&self.input[start..self.pos])
            .map_err(|_| self.error("invalid UTF-8 in identifier"))?;
        Ok(Some(ident))
    }

    /// Read a single path EvalString (stopping at space, `:`, `|`, newline, or EOF).
    pub fn read_path(&mut self, evals: &mut EvalArena) -> Result<Option<EvalSpan>, ParseError> {
        self.skip_spaces_and_continuations();
        self.last_token_start = self.pos;
        if self.pos >= self.input.len() {
            return Ok(None);
        }
        if matches!(self.input[self.pos], b' ' | b':' | b'|' | b'\r' | b'\n') {
            return Ok(None);
        }
        let span = self.read_eval_string(evals, true)?;
        Ok(Some(span))
    }

    /// Read a variable value EvalString (until unescaped newline or EOF).
    pub fn read_var_value(&mut self, evals: &mut EvalArena) -> Result<EvalSpan, ParseError> {
        self.skip_spaces_and_continuations();
        self.last_token_start = self.pos;
        self.read_eval_string(evals, false)
    }

    fn read_eval_string(
        &mut self,
        evals: &mut EvalArena,
        path: bool,
    ) -> Result<EvalSpan, ParseError> {
        let span_start = evals.begin();
        loop {
            let chunk_start = self.pos;
            let stop = if path {
                find_path_stop(&self.input[self.pos..])
            } else {
                memchr3(b'$', b'\n', b'\r', &self.input[self.pos..])
            };
            let chunk_end = match stop {
                Some(rel) => self.pos + rel,
                None => self.input.len(),
            };
            if chunk_end > chunk_start {
                let text = std::str::from_utf8(&self.input[chunk_start..chunk_end])
                    .map_err(|_| self.error_at(chunk_start, "invalid UTF-8 in manifest"))?;
                evals.push_literal(span_start, text);
            }
            self.pos = chunk_end;

            if self.pos >= self.input.len() {
                break;
            }

            let b = self.input[self.pos];
            match b {
                b'$' => {
                    let dollar_pos = self.pos;
                    self.pos += 1;
                    if self.pos >= self.input.len() {
                        return Err(self.error_at(
                            dollar_pos,
                            "bad $-escape (literal $ must be written as $$)",
                        ));
                    }
                    let next = self.input[self.pos];
                    match next {
                        b'$' => {
                            evals.push_literal(span_start, "$");
                            self.pos += 1;
                        }
                        b' ' => {
                            evals.push_literal(span_start, " ");
                            self.pos += 1;
                        }
                        b':' => {
                            evals.push_literal(span_start, ":");
                            self.pos += 1;
                        }
                        b'\n' => {
                            self.pos += 1;
                            self.skip_spaces();
                        }
                        b'\r' => {
                            if self.pos + 1 < self.input.len() && self.input[self.pos + 1] == b'\n'
                            {
                                self.pos += 2;
                                self.skip_spaces();
                            } else {
                                return Err(self.error_at(
                                    dollar_pos,
                                    "bad $-escape (literal $ must be written as $$)",
                                ));
                            }
                        }
                        b'{' => {
                            self.pos += 1;
                            let var_start = self.pos;
                            while self.pos < self.input.len() && is_ident_byte(self.input[self.pos])
                            {
                                self.pos += 1;
                            }
                            if self.pos == var_start
                                || self.pos >= self.input.len()
                                || self.input[self.pos] != b'}'
                            {
                                return Err(self.error_at(
                                    dollar_pos,
                                    "bad $-escape (literal $ must be written as $$)",
                                ));
                            }
                            let var = std::str::from_utf8(&self.input[var_start..self.pos])
                                .map_err(|_| {
                                    self.error_at(var_start, "invalid UTF-8 in variable")
                                })?;
                            evals.push_variable(var);
                            self.pos += 1;
                        }
                        _ if is_simple_var_byte(next) => {
                            let var_start = self.pos;
                            self.pos += 1;
                            while self.pos < self.input.len()
                                && is_simple_var_byte(self.input[self.pos])
                            {
                                self.pos += 1;
                            }
                            let var = std::str::from_utf8(&self.input[var_start..self.pos])
                                .map_err(|_| {
                                    self.error_at(var_start, "invalid UTF-8 in variable")
                                })?;
                            evals.push_variable(var);
                        }
                        _ => {
                            return Err(self.error_at(
                                dollar_pos,
                                "bad $-escape (literal $ must be written as $$)",
                            ));
                        }
                    }
                }
                b'\r' => {
                    if self.pos + 1 < self.input.len() && self.input[self.pos + 1] == b'\n' {
                        if !path {
                            self.pos += 2;
                        }
                        break;
                    }
                    return Err(self.error_at(self.pos, "unexpected carriage return"));
                }
                b'\n' => {
                    if !path {
                        self.pos += 1;
                    }
                    break;
                }
                b' ' | b':' | b'|' if path => {
                    break;
                }
                _ => unreachable!(),
            }
        }
        Ok(evals.finish(span_start))
    }

    fn skip_spaces(&mut self) {
        while self.pos < self.input.len() && self.input[self.pos] == b' ' {
            self.pos += 1;
        }
    }

    fn skip_spaces_and_continuations(&mut self) {
        loop {
            self.skip_spaces();
            if !self.try_skip_line_continuation() {
                break;
            }
        }
    }

    fn try_skip_line_continuation(&mut self) -> bool {
        if self.pos + 1 < self.input.len() && self.input[self.pos] == b'$' {
            if self.input[self.pos + 1] == b'\n' {
                self.pos += 2;
                return true;
            }
            if self.pos + 2 < self.input.len()
                && self.input[self.pos + 1] == b'\r'
                && self.input[self.pos + 2] == b'\n'
            {
                self.pos += 3;
                return true;
            }
        }
        false
    }

    fn skip_comment(&mut self) {
        if let Some(rel) = memchr(b'\n', &self.input[self.pos..]) {
            self.pos += rel + 1;
        } else {
            self.pos = self.input.len();
        }
    }
}

fn find_path_stop(slice: &[u8]) -> Option<usize> {
    let a = memchr3(b'$', b' ', b'\n', slice);
    let prefix = match a {
        Some(idx) => &slice[..idx],
        None => slice,
    };
    let b = memchr3(b':', b'|', b'\r', prefix);
    match (a, b) {
        (_, Some(idx)) => Some(idx),
        (Some(idx), None) => Some(idx),
        (None, None) => None,
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_simple_var_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

#[cfg(test)]
mod tests {
    use jonin_graph::TokenKind;

    use super::*;

    fn collect_tokens(input: &str) -> Result<Vec<Token>, ParseError> {
        let mut lex = Lexer::new("test.ninja", input.as_bytes());
        let mut out = Vec::new();
        loop {
            let tok = lex.read_token()?;
            out.push(tok);
            if tok == Token::Eof {
                break;
            }
        }
        Ok(out)
    }

    #[test]
    fn lex_keywords_and_punctuation() {
        let toks = collect_tokens(
            "# comment\nrule cc\n  command = gcc\nbuild out: cc in | imp || ord |@ val\ndefault out\npool link\ninclude a.ninja\nsubninja b.ninja\n",
        )
        .expect("lex valid manifest");
        assert_eq!(
            toks,
            vec![
                Token::Rule,
                Token::Ident,
                Token::Newline,
                Token::Indent,
                Token::Ident,
                Token::Equals,
                Token::Ident,
                Token::Newline,
                Token::Build,
                Token::Ident,
                Token::Colon,
                Token::Ident,
                Token::Ident,
                Token::Pipe,
                Token::Ident,
                Token::Pipe2,
                Token::Ident,
                Token::PipeAt,
                Token::Ident,
                Token::Newline,
                Token::Default,
                Token::Ident,
                Token::Newline,
                Token::Pool,
                Token::Ident,
                Token::Newline,
                Token::Include,
                Token::Ident,
                Token::Newline,
                Token::Subninja,
                Token::Ident,
                Token::Newline,
                Token::Eof,
            ]
        );
    }

    #[test]
    fn lex_rejects_tabs() {
        let err = collect_tokens("\tcommand = cc\n").expect_err("tab should fail");
        assert_eq!(err.line, 1);
        assert_eq!(err.col, 1);
        assert_eq!(err.message, "tabs are not allowed, use spaces");
    }

    #[test]
    fn lex_var_value_escapes_and_continuation() {
        let input = "cc $flags ${a.b} $$ $: $ $\n  # not a comment\r\n";
        let mut lex = Lexer::new("test.ninja", input.as_bytes());
        let mut evals = EvalArena::default();
        let span = lex.read_var_value(&mut evals).expect("read var value");
        let items: Vec<_> = evals.tokens(span).collect();
        assert_eq!(
            items,
            vec![
                (TokenKind::Literal, "cc "),
                (TokenKind::Variable, "flags"),
                (TokenKind::Literal, " "),
                (TokenKind::Variable, "a.b"),
                (TokenKind::Literal, " $ :  # not a comment"),
            ]
        );
        assert!(lex.is_eof());
    }

    #[test]
    fn lex_path_handles_escaped_space_and_colon() {
        let input = "C$:/my$ dir/foo.o other.o: cc\n";
        let mut lex = Lexer::new("test.ninja", input.as_bytes());
        let mut evals = EvalArena::default();

        let p1 = lex.read_path(&mut evals).expect("p1").expect("some p1");
        let p2 = lex.read_path(&mut evals).expect("p2").expect("some p2");
        assert_eq!(lex.read_path(&mut evals).expect("stop at colon"), None);
        assert_eq!(lex.read_token().expect("colon"), Token::Colon);

        assert_eq!(evals.as_single_literal(p1), Some("C:/my dir/foo.o"));
        assert_eq!(evals.as_single_literal(p2), Some("other.o"));
    }

    #[test]
    fn lex_rejects_bad_dollar_escape() {
        let mut lex = Lexer::new("test.ninja", b"foo $!bar\n");
        let mut evals = EvalArena::default();
        let err = lex.read_var_value(&mut evals).expect_err("bad escape");
        assert_eq!(err.line, 1);
        assert_eq!(err.col, 5);
        assert!(err.message.contains("bad $-escape"));
    }

    #[test]
    fn lex_rejects_unclosed_braced_var() {
        let mut lex = Lexer::new("test.ninja", b"foo ${unclosed\n");
        let mut evals = EvalArena::default();
        let err = lex.read_var_value(&mut evals).expect_err("unclosed brace");
        assert_eq!(err.line, 1);
        assert_eq!(err.col, 5);
        assert!(err.message.contains("bad $-escape"));
    }
}
