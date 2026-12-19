use hashbrown::HashTable;

use crate::eval::{EvalArena, EvalSpan, TokenKind};
use crate::id::{ScopeId, VarId};
use crate::path::hash_bytes;

#[derive(Debug, Default)]
pub struct VarArena {
    text: String,
    ends: Vec<u32>,
    index: HashTable<VarId>,
}

impl VarArena {
    pub fn raw_bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    pub fn raw_ends(&self) -> &[u32] {
        &self.ends
    }

    pub fn from_raw(bytes: Vec<u8>, ends: Vec<u32>) -> Self {
        let mut index = HashTable::with_capacity(ends.len());
        let mut start = 0usize;
        for (i, &end) in ends.iter().enumerate() {
            let end = end as usize;
            let h = hash_bytes(&bytes[start..end]);
            let id = VarId(i as u32);
            index.insert_unique(h, id, |&existing| {
                let (s, e) = var_span(&ends, existing.0 as usize);
                hash_bytes(&bytes[s..e])
            });
            start = end;
        }
        Self {
            text: String::from_utf8(bytes).expect("var names are valid UTF-8"),
            ends,
            index,
        }
    }

    pub fn get(&self, name: &str) -> Option<VarId> {
        let h = hash_bytes(name.as_bytes());
        self.index.find(h, |&id| self.name(id) == name).copied()
    }

    pub fn intern(&mut self, name: &str) -> VarId {
        let h = hash_bytes(name.as_bytes());
        if let Some(&id) = self.index.find(h, |&id| {
            let (s, e) = var_span(&self.ends, id.0 as usize);
            self.text.as_bytes()[s..e] == *name.as_bytes()
        }) {
            return id;
        }
        let id = VarId(u32::try_from(self.ends.len()).expect("var count exceeds u32::MAX"));
        self.text.push_str(name);
        let end = u32::try_from(self.text.len()).expect("var arena exceeds 4 GiB");
        self.ends.push(end);
        let bytes = self.text.as_bytes();
        let ends = &self.ends;
        self.index.insert_unique(h, id, |&existing| {
            let (s, e) = var_span(ends, existing.0 as usize);
            hash_bytes(&bytes[s..e])
        });
        id
    }

    pub fn name(&self, id: VarId) -> &str {
        let (s, e) = var_span(&self.ends, id.0 as usize);
        &self.text[s..e]
    }
}

fn var_span(ends: &[u32], index: usize) -> (usize, usize) {
    let start = index.checked_sub(1).map_or(0, |prev| ends[prev] as usize);
    let end = ends[index] as usize;
    (start, end)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BindingRange {
    pub start: u32,
    pub len: u32,
}

impl BindingRange {
    pub const EMPTY: Self = Self { start: 0, len: 0 };

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingEntry {
    pub var: VarId,
    pub value: EvalSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeRecord {
    pub parent: Option<ScopeId>,
    pub bindings_start: u32,
    pub bindings_len: u32,
}

#[derive(Debug)]
pub struct BindingStore {
    pub vars: VarArena,
    pub evals: EvalArena,
    pub entries: Vec<BindingEntry>,
    scope_parents: Vec<Option<ScopeId>>,
    scope_bindings: Vec<Vec<(VarId, EvalSpan)>>,
}

impl Default for BindingStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingStore {
    pub fn new() -> Self {
        Self {
            vars: VarArena::default(),
            evals: EvalArena::default(),
            entries: Vec::new(),
            scope_parents: vec![None],
            scope_bindings: vec![Vec::new()],
        }
    }

    pub fn new_scope(&mut self, parent: ScopeId) -> ScopeId {
        let id =
            ScopeId(u32::try_from(self.scope_parents.len()).expect("scope count exceeds u32::MAX"));
        self.scope_parents.push(Some(parent));
        self.scope_bindings.push(Vec::new());
        id
    }

    pub fn scope_parent(&self, scope: ScopeId) -> Option<ScopeId> {
        self.scope_parents[scope.0 as usize]
    }

    pub fn scope_count(&self) -> usize {
        self.scope_parents.len()
    }

    pub fn scope_bindings(&self, scope: ScopeId) -> &[(VarId, EvalSpan)] {
        &self.scope_bindings[scope.0 as usize]
    }

    pub fn from_parts(
        vars: VarArena,
        evals: EvalArena,
        entries: Vec<BindingEntry>,
        scope_parents: Vec<Option<ScopeId>>,
        scope_bindings: Vec<Vec<(VarId, EvalSpan)>>,
    ) -> Self {
        Self {
            vars,
            evals,
            entries,
            scope_parents,
            scope_bindings,
        }
    }

    pub fn set_scope_var(&mut self, scope: ScopeId, name: &str, value: &str) {
        let var = self.vars.intern(name);
        let span = self.evals.push_plain(value);
        let table = &mut self.scope_bindings[scope.0 as usize];
        match table.binary_search_by_key(&var, |&(v, _)| v) {
            Ok(i) => table[i].1 = span,
            Err(i) => table.insert(i, (var, span)),
        }
    }

    pub fn lookup_scope_var(&self, mut scope: ScopeId, name: &str) -> Option<&str> {
        let var = self.vars.get(name)?;
        loop {
            let table = &self.scope_bindings[scope.0 as usize];
            if let Ok(i) = table.binary_search_by_key(&var, |&(v, _)| v) {
                return self.evals.as_single_literal(table[i].1);
            }
            scope = self.scope_parents[scope.0 as usize]?;
        }
    }

    pub fn begin_bindings(&self) -> u32 {
        u32::try_from(self.entries.len()).expect("binding count exceeds u32::MAX")
    }

    pub fn push_binding(&mut self, name: &str, value: EvalSpan) {
        let var = self.vars.intern(name);
        self.entries.push(BindingEntry { var, value });
    }

    pub fn finish_bindings(&self, start: u32) -> BindingRange {
        let len =
            u32::try_from(self.entries.len()).expect("binding count exceeds u32::MAX") - start;
        BindingRange { start, len }
    }

    pub fn lookup_range(&self, range: BindingRange, var: VarId) -> Option<EvalSpan> {
        let start = range.start as usize;
        let end = start + range.len as usize;
        self.entries[start..end]
            .iter()
            .rev()
            .find(|entry| entry.var == var)
            .map(|entry| entry.value)
    }

    pub fn expand_in_scope(&self, span: EvalSpan, scope: ScopeId, out: &mut String) {
        out.clear();
        self.append_expanded_in_scope(span, scope, out);
    }

    pub fn append_expanded_in_scope(&self, span: EvalSpan, scope: ScopeId, out: &mut String) {
        if let Some(lit) = self.evals.as_single_literal(span) {
            out.push_str(lit);
            return;
        }
        for (kind, text) in self.evals.tokens(span) {
            match kind {
                TokenKind::Literal => out.push_str(text),
                TokenKind::Variable => {
                    if let Some(val) = self.lookup_scope_var(scope, text) {
                        out.push_str(val);
                    }
                }
            }
        }
    }
}

pub fn append_shell_escaped(path: &str, posix: bool, out: &mut String) {
    if posix {
        if path.bytes().all(is_safe_posix_byte) && !path.is_empty() {
            out.push_str(path);
            return;
        }
        out.push('\'');
        for ch in path.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
    } else {
        let needs_quote =
            path.is_empty() || path.bytes().any(|b| b == b' ' || b == b'\t' || b == b'"');
        if !needs_quote {
            out.push_str(path);
            return;
        }
        out.push('"');
        let mut backslashes = 0usize;
        for ch in path.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push('"');
            } else {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
        for _ in 0..backslashes * 2 {
            out.push('\\');
        }
        out.push('"');
    }
}

fn is_safe_posix_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.' | b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_lookup_inherits_and_shadows() {
        let mut store = BindingStore::new();
        store.set_scope_var(ScopeId::ROOT, "cc", "clang");
        store.set_scope_var(ScopeId::ROOT, "flags", "-O2");

        let child = store.new_scope(ScopeId::ROOT);
        store.set_scope_var(child, "flags", "-O3");

        assert_eq!(store.lookup_scope_var(ScopeId::ROOT, "cc"), Some("clang"));
        assert_eq!(store.lookup_scope_var(ScopeId::ROOT, "flags"), Some("-O2"));
        assert_eq!(store.lookup_scope_var(child, "cc"), Some("clang"));
        assert_eq!(store.lookup_scope_var(child, "flags"), Some("-O3"));
        assert_eq!(store.lookup_scope_var(child, "missing"), None);
    }

    #[test]
    fn shell_escape_posix_and_windows() {
        let mut out = String::new();
        append_shell_escaped("a/b.o", true, &mut out);
        assert_eq!(out, "a/b.o");

        out.clear();
        append_shell_escaped("a b/c'd.o", true, &mut out);
        assert_eq!(out, "'a b/c'\\''d.o'");

        out.clear();
        append_shell_escaped("a b\\c.obj", false, &mut out);
        assert_eq!(out, "\"a b\\c.obj\"");

        out.clear();
        append_shell_escaped("a \"b\"\\", false, &mut out);
        assert_eq!(out, "\"a \\\"b\\\"\\\\\"");
    }
}
