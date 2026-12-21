use std::borrow::Cow;
use std::sync::OnceLock;

use hashbrown::HashTable;

use crate::id::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStyle {
    Posix,
    Windows,
}

impl PathStyle {
    pub const NATIVE: Self = if cfg!(windows) {
        Self::Windows
    } else {
        Self::Posix
    };
}

pub fn canonicalize_path(path: &str, style: PathStyle) -> Cow<'_, str> {
    canonicalize_path_with_slash_bits(path, style).0
}

pub fn canonicalize_path_with_slash_bits(path: &str, style: PathStyle) -> (Cow<'_, str>, u64) {
    if is_already_canonical(path, style) {
        return (Cow::Borrowed(path), 0);
    }
    let mut out = String::with_capacity(path.len());
    let bits = canonicalize_into_with_slash_bits(path, style, &mut out);
    (Cow::Owned(out), bits)
}

pub fn canonicalize_into(path: &str, style: PathStyle, out: &mut String) {
    let _ = canonicalize_into_with_slash_bits(path, style, out);
}

pub fn canonicalize_into_with_slash_bits(path: &str, style: PathStyle, out: &mut String) -> u64 {
    out.clear();
    if path.is_empty() {
        return 0;
    }

    let bytes = path.as_bytes();
    let is_sep = |b: u8| b == b'/' || (style == PathStyle::Windows && b == b'\\');

    let mut pos = 0;
    let mut prefix_len = 0;
    let mut is_absolute = false;

    if style == PathStyle::Windows
        && bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
    {
        out.push(bytes[0] as char);
        out.push(':');
        pos = 2;
        if pos < bytes.len() && is_sep(bytes[pos]) {
            out.push(bytes[pos] as char);
            is_absolute = true;
            while pos < bytes.len() && is_sep(bytes[pos]) {
                pos += 1;
            }
        }
        prefix_len = out.len();
    } else if style == PathStyle::Windows
        && bytes.len() >= 2
        && is_sep(bytes[0])
        && is_sep(bytes[1])
    {
        out.push(bytes[0] as char);
        out.push(bytes[1] as char);
        pos = 2;
        while pos < bytes.len() && is_sep(bytes[pos]) {
            pos += 1;
        }
        is_absolute = true;
        prefix_len = out.len();
    } else if is_sep(bytes[0]) {
        out.push(bytes[0] as char);
        is_absolute = true;
        while pos < bytes.len() && is_sep(bytes[pos]) {
            pos += 1;
        }
        prefix_len = out.len();
    }

    let mut component_starts: Vec<usize> = Vec::new();
    let mut leading_parents = 0usize;
    let mut pending_sep: char = '/';

    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && !is_sep(bytes[pos]) {
            pos += 1;
        }
        let comp = &path[start..pos];
        let sep_after = if pos < bytes.len() {
            bytes[pos] as char
        } else {
            '/'
        };
        while pos < bytes.len() && is_sep(bytes[pos]) {
            pos += 1;
        }

        if comp.is_empty() || comp == "." {
            pending_sep = sep_after;
            continue;
        }
        if comp == ".." {
            if let Some(prev_start) = component_starts.pop() {
                out.truncate(prev_start);
            } else if !is_absolute {
                if out.len() > prefix_len && !out.ends_with('/') && !out.ends_with('\\') {
                    out.push(pending_sep);
                }
                out.push_str("..");
                leading_parents += 1;
            }
            pending_sep = sep_after;
            continue;
        }

        let need_sep = out.len() > prefix_len && !out.ends_with('/') && !out.ends_with('\\');
        let saved = out.len();
        if need_sep {
            out.push(pending_sep);
        }
        out.push_str(comp);
        component_starts.push(saved);
        pending_sep = sep_after;
    }

    if out.is_empty() && leading_parents == 0 {
        out.push('.');
    }

    if style != PathStyle::Windows {
        return 0;
    }

    let mut bits = 0u64;
    let mut mask = 1u64;
    // SAFETY: replacing single ASCII byte '\\' with '/' preserves UTF-8 validity.
    for b in unsafe { out.as_bytes_mut() } {
        match *b {
            b'\\' => {
                bits |= mask;
                *b = b'/';
                mask = mask.wrapping_shl(1);
            }
            b'/' => {
                mask = mask.wrapping_shl(1);
            }
            _ => {}
        }
    }
    bits
}

pub fn decanonicalize_path(path: &str, slash_bits: u64) -> Cow<'_, str> {
    if slash_bits == 0 {
        return Cow::Borrowed(path);
    }
    let mut out = path.as_bytes().to_vec();
    let mut mask = 1u64;
    for b in &mut out {
        if *b == b'/' {
            if slash_bits & mask != 0 {
                *b = b'\\';
            }
            mask = mask.wrapping_shl(1);
        }
    }
    Cow::Owned(String::from_utf8(out).expect("ASCII slash replacement preserves UTF-8"))
}

fn is_already_canonical(path: &str, style: PathStyle) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    if bytes.len() == 1 && bytes[0] == b'.' {
        return true;
    }

    let mut start = 0;
    if style == PathStyle::Windows {
        if bytes.contains(&b'\\') {
            return false;
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            start = 2;
            if start < bytes.len() && bytes[start] == b'/' {
                start += 1;
                if start == bytes.len() {
                    return true;
                }
            }
        } else if bytes.starts_with(b"//") {
            start = 2;
            if start == bytes.len() || bytes[start] == b'/' {
                return false;
            }
        }
    }

    if start == 0 && bytes[0] == b'/' {
        start = 1;
        if start == bytes.len() {
            return true;
        }
    }

    if bytes[bytes.len() - 1] == b'/' {
        return false;
    }

    let mut seen_normal = false;
    for comp in path[start..].split('/') {
        if comp.is_empty() || comp == "." {
            return false;
        }
        if comp == ".." {
            if seen_normal || start > 0 && path.as_bytes()[start - 1] == b'/' {
                return false;
            }
        } else {
            seen_normal = true;
        }
    }
    true
}

pub(crate) fn hash_bytes(mut bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut hash = bytes.len() as u64;
    while bytes.len() >= 8 {
        let word = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        bytes = &bytes[8..];
    }
    if bytes.len() >= 4 {
        let word = u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        bytes = &bytes[4..];
    }
    if bytes.len() >= 2 {
        let word = u64::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        bytes = &bytes[2..];
    }
    if !bytes.is_empty() {
        hash = (hash.rotate_left(5) ^ u64::from(bytes[0])).wrapping_mul(K);
    }
    hash ^ (hash >> 32)
}

#[derive(Debug, Default)]
pub struct PathArena {
    text: String,
    ends: Vec<u32>,
    slash_bits: Vec<u64>,
    index: OnceLock<HashTable<NodeId>>,
}

impl PathArena {
    pub fn with_capacity(node_capacity: usize, byte_capacity: usize) -> Self {
        Self {
            text: String::with_capacity(byte_capacity),
            ends: Vec::with_capacity(node_capacity),
            slash_bits: Vec::new(),
            index: OnceLock::from(HashTable::with_capacity(node_capacity)),
        }
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn raw_bytes(&self) -> &[u8] {
        self.text.as_bytes()
    }

    pub fn raw_ends(&self) -> &[u32] {
        &self.ends
    }

    pub fn raw_slash_bits(&self) -> &[u64] {
        &self.slash_bits
    }

    pub fn slash_bits(&self, id: NodeId) -> u64 {
        self.slash_bits.get(id.0 as usize).copied().unwrap_or(0)
    }

    pub fn set_slash_bits(&mut self, id: NodeId, bits: u64) {
        if bits == 0 && self.slash_bits.is_empty() {
            return;
        }
        let idx = id.0 as usize;
        if idx >= self.slash_bits.len() {
            self.slash_bits.resize(idx + 1, 0);
        }
        self.slash_bits[idx] = bits;
    }

    pub fn from_raw(bytes: Vec<u8>, ends: Vec<u32>) -> Self {
        Self {
            text: String::from_utf8(bytes).expect("node paths are valid UTF-8"),
            ends,
            slash_bits: Vec::new(),
            index: OnceLock::new(),
        }
    }

    fn build_index(bytes: &[u8], ends: &[u32]) -> HashTable<NodeId> {
        let mut index = HashTable::with_capacity(ends.len());
        let mut start = 0usize;
        for (i, &end) in ends.iter().enumerate() {
            let end = end as usize;
            let h = hash_bytes(&bytes[start..end]);
            let id = NodeId(i as u32);
            index.insert_unique(h, id, |&existing| {
                let (s, e) = span_of(ends, existing.0 as usize);
                hash_bytes(&bytes[s..e])
            });
            start = end;
        }
        index
    }

    pub fn get(&self, path: &str) -> Option<NodeId> {
        let index = self
            .index
            .get_or_init(|| Self::build_index(self.text.as_bytes(), &self.ends));
        let h = hash_bytes(path.as_bytes());
        index.find(h, |&id| self.path(id) == path).copied()
    }

    pub fn intern(&mut self, path: &str) -> (NodeId, bool) {
        if self.index.get().is_none() {
            let built = Self::build_index(self.text.as_bytes(), &self.ends);
            let _ = self.index.set(built);
        }
        let index = self.index.get_mut().expect("index initialized");
        let h = hash_bytes(path.as_bytes());
        if let Some(&id) = index.find(h, |&id| {
            let (s, e) = span_of(&self.ends, id.0 as usize);
            self.text.as_bytes()[s..e] == *path.as_bytes()
        }) {
            return (id, false);
        }

        let id = NodeId(u32::try_from(self.ends.len()).expect("node count exceeds u32::MAX"));
        self.text.push_str(path);
        let end = u32::try_from(self.text.len()).expect("path arena exceeds 4 GiB");
        self.ends.push(end);
        let bytes = self.text.as_bytes();
        let ends = &self.ends;
        index.insert_unique(h, id, |&existing| {
            let (s, e) = span_of(ends, existing.0 as usize);
            hash_bytes(&bytes[s..e])
        });
        (id, true)
    }

    pub fn path(&self, id: NodeId) -> &str {
        let (start, end) = span_of(&self.ends, id.0 as usize);
        &self.text[start..end]
    }
}

fn span_of(ends: &[u32], index: usize) -> (usize, usize) {
    let start = index.checked_sub(1).map_or(0, |prev| ends[prev] as usize);
    let end = ends[index] as usize;
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_posix_paths() {
        let cases = [
            ("foo/bar.o", "foo/bar.o"),
            ("./foo/bar.o", "foo/bar.o"),
            ("foo//bar/./baz.o", "foo/bar/baz.o"),
            ("foo/bar/../baz.o", "foo/baz.o"),
            ("foo/bar/../../baz.o", "baz.o"),
            ("../foo/bar", "../foo/bar"),
            ("../../foo/../bar", "../../bar"),
            ("/a/b/../c/", "/a/c"),
            ("/../a", "/a"),
            ("/", "/"),
            ("./", "."),
            (".", "."),
            ("a/b/", "a/b"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                canonicalize_path(input, PathStyle::Posix),
                expected,
                "input={input}"
            );
        }
    }

    #[test]
    fn canonicalize_windows_paths() {
        let cases = [
            (r"foo\bar\baz.obj", "foo/bar/baz.obj"),
            (r"C:\src\..\obj\a.obj", "C:/obj/a.obj"),
            (r"C:\..\a.obj", "C:/a.obj"),
            (r"C:\", "C:/"),
            (r"C:foo\.\bar", "C:foo/bar"),
            (r"\\server\share\a\..\b", "//server/share/b"),
            ("C:/already/clean.obj", "C:/already/clean.obj"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                canonicalize_path(input, PathStyle::Windows),
                expected,
                "input={input}"
            );
        }
    }

    #[test]
    fn canonicalize_borrows_clean_path() {
        assert!(matches!(
            canonicalize_path("src/main.cpp", PathStyle::Posix),
            Cow::Borrowed("src/main.cpp")
        ));
        assert!(matches!(
            canonicalize_path("C:/src/main.cpp", PathStyle::Windows),
            Cow::Borrowed("C:/src/main.cpp")
        ));
    }

    #[test]
    fn path_arena_intern_and_lookup() {
        let mut arena = PathArena::default();
        let (a, new_a) = arena.intern("src/a.cpp");
        let (b, new_b) = arena.intern("src/b.cpp");
        let (a2, new_a2) = arena.intern("src/a.cpp");

        assert!(new_a);
        assert!(new_b);
        assert!(!new_a2);
        assert_eq!(a, a2);
        assert_eq!(arena.len(), 2);
        assert_eq!(arena.path(a), "src/a.cpp");
        assert_eq!(arena.path(b), "src/b.cpp");
        assert_eq!(arena.get("src/b.cpp"), Some(b));
        assert_eq!(arena.get("src/missing.cpp"), None);
    }

    #[test]
    fn windows_slash_bits_roundtrip() {
        let (canon, bits) =
            canonicalize_path_with_slash_bits(r"D:\src\dir/file.cc", PathStyle::Windows);
        assert_eq!(canon, "D:/src/dir/file.cc");
        assert_eq!(decanonicalize_path(&canon, bits), r"D:\src\dir/file.cc");

        let (canon2, bits2) = canonicalize_path_with_slash_bits("src/clean.cc", PathStyle::Windows);
        assert_eq!(bits2, 0);
        assert!(matches!(
            decanonicalize_path(&canon2, bits2),
            Cow::Borrowed("src/clean.cc")
        ));
    }
}
