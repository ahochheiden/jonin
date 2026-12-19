const VAR_BIT: u32 = 1 << 31;
const LEN_MASK: u32 = !VAR_BIT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Literal,
    Variable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvalToken {
    pub start: u32,
    pub len_and_kind: u32,
}

impl EvalToken {
    pub fn new(start: u32, len: u32, kind: TokenKind) -> Self {
        assert!(len <= LEN_MASK, "eval token exceeds 2 GiB");
        let tag = match kind {
            TokenKind::Literal => 0,
            TokenKind::Variable => VAR_BIT,
        };
        Self {
            start,
            len_and_kind: len | tag,
        }
    }

    pub fn kind(self) -> TokenKind {
        if self.len_and_kind & VAR_BIT != 0 {
            TokenKind::Variable
        } else {
            TokenKind::Literal
        }
    }

    pub fn len(self) -> usize {
        (self.len_and_kind & LEN_MASK) as usize
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EvalSpan {
    pub start: u32,
    pub len: u32,
}

impl EvalSpan {
    pub const EMPTY: Self = Self { start: 0, len: 0 };

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

#[derive(Debug, Default)]
pub struct EvalArena {
    text: String,
    tokens: Vec<EvalToken>,
}

impl EvalArena {
    pub fn with_capacity(text_bytes: usize, token_count: usize) -> Self {
        Self {
            text: String::with_capacity(text_bytes),
            tokens: Vec::with_capacity(token_count),
        }
    }

    pub fn raw_text(&self) -> &[u8] {
        self.text.as_bytes()
    }

    pub fn raw_tokens(&self) -> &[EvalToken] {
        &self.tokens
    }

    pub fn from_raw(text: Vec<u8>, tokens: Vec<EvalToken>) -> Self {
        Self {
            text: String::from_utf8(text).expect("eval text is valid UTF-8"),
            tokens,
        }
    }

    pub fn begin(&self) -> u32 {
        u32::try_from(self.tokens.len()).expect("eval token count exceeds u32::MAX")
    }

    pub fn push_literal(&mut self, span_start: u32, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.tokens.len() > span_start as usize {
            if let Some(last) = self.tokens.last_mut() {
                if last.kind() == TokenKind::Literal
                    && last.start as usize + last.len() == self.text.len()
                {
                    let next_len = last.len() + text.len();
                    assert!(next_len <= LEN_MASK as usize, "eval token exceeds 2 GiB");
                    self.text.push_str(text);
                    last.len_and_kind = next_len as u32;
                    return;
                }
            }
        }
        let start = u32::try_from(self.text.len()).expect("eval text arena exceeds 4 GiB");
        self.text.push_str(text);
        self.tokens
            .push(EvalToken::new(start, text.len() as u32, TokenKind::Literal));
    }

    pub fn push_variable(&mut self, name: &str) {
        assert!(!name.is_empty(), "variable name cannot be empty");
        let start = u32::try_from(self.text.len()).expect("eval text arena exceeds 4 GiB");
        self.text.push_str(name);
        self.tokens.push(EvalToken::new(
            start,
            name.len() as u32,
            TokenKind::Variable,
        ));
    }

    pub fn finish(&self, start: u32) -> EvalSpan {
        let len =
            u32::try_from(self.tokens.len()).expect("eval token count exceeds u32::MAX") - start;
        EvalSpan { start, len }
    }

    pub fn rewind(&mut self, span: EvalSpan) {
        if span.len == 0 {
            return;
        }
        let start = span.start as usize;
        debug_assert_eq!(start + span.len as usize, self.tokens.len());
        self.text.truncate(self.tokens[start].start as usize);
        self.tokens.truncate(start);
    }

    pub fn push_plain(&mut self, text: &str) -> EvalSpan {
        if text.is_empty() {
            return EvalSpan::EMPTY;
        }
        let start = self.begin();
        self.push_literal(start, text);
        self.finish(start)
    }

    pub fn tokens(&self, span: EvalSpan) -> impl Iterator<Item = (TokenKind, &str)> + '_ {
        let start = span.start as usize;
        let end = start + span.len as usize;
        self.tokens[start..end].iter().map(|tok| {
            let s = tok.start as usize;
            let e = s + tok.len();
            (tok.kind(), &self.text[s..e])
        })
    }

    pub fn as_single_literal(&self, span: EvalSpan) -> Option<&str> {
        if span.len == 0 {
            return Some("");
        }
        if span.len != 1 {
            return None;
        }
        let tok = self.tokens[span.start as usize];
        if tok.kind() != TokenKind::Literal {
            return None;
        }
        let s = tok.start as usize;
        let e = s + tok.len();
        Some(&self.text[s..e])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_arena_merges_adjacent_literals() {
        let mut arena = EvalArena::default();
        let start = arena.begin();
        arena.push_literal(start, "cc ");
        arena.push_literal(start, "-O2 ");
        arena.push_variable("in");
        arena.push_literal(start, " -o ");
        arena.push_variable("out");
        let span = arena.finish(start);

        let items: Vec<_> = arena.tokens(span).collect();
        assert_eq!(
            items,
            vec![
                (TokenKind::Literal, "cc -O2 "),
                (TokenKind::Variable, "in"),
                (TokenKind::Literal, " -o "),
                (TokenKind::Variable, "out"),
            ]
        );
    }

    #[test]
    fn eval_arena_rewind_drops_last_span() {
        let mut arena = EvalArena::default();
        let kept = arena.push_plain("kept");
        let start = arena.begin();
        arena.push_literal(start, "dir/");
        arena.push_variable("name");
        let dropped = arena.finish(start);
        arena.rewind(dropped);
        arena.rewind(EvalSpan::EMPTY);
        assert_eq!(arena.raw_text(), b"kept");
        assert_eq!(arena.raw_tokens().len(), 1);

        let next = arena.push_plain("next");
        assert_eq!(arena.as_single_literal(kept), Some("kept"));
        assert_eq!(arena.as_single_literal(next), Some("next"));
    }

    #[test]
    fn eval_arena_single_literal_fast_path() {
        let mut arena = EvalArena::default();
        let plain = arena.push_plain("value");
        assert_eq!(arena.as_single_literal(plain), Some("value"));
        assert_eq!(arena.as_single_literal(EvalSpan::EMPTY), Some(""));

        let start = arena.begin();
        arena.push_variable("foo");
        let var = arena.finish(start);
        assert_eq!(arena.as_single_literal(var), None);
    }
}
