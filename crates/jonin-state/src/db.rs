use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use hashbrown::{HashMap, HashTable};

use crate::ninja_deps::{ninja_mtime_to_unix_nanos, NinjaDepsLog};
use crate::ninja_log::NinjaLog;

pub const DB_MAGIC: [u8; 8] = *b"JONINDB\0";
pub const DB_VERSION: u32 = 1;
pub const DB_HEADER_BYTES: usize = 12;

pub type DbPathId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BuildHash(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CachedFileState {
    pub exists: bool,
    pub mtime_nanos: i64,
    pub size: u64,
    pub digest: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildRecord {
    pub hash: BuildHash,
    pub command_hash: u64,
    pub output_mtime_nanos: i64,
    pub discovered_deps: Vec<DbPathId>,
    pub duration_ms: u32,
    pub peak_rss_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbError {
    InvalidMagic,
    UnsupportedVersion(u32),
    Truncated,
    InvalidUtf8,
    InvalidData(&'static str),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "invalid .jonin_db magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported .jonin_db version {v}"),
            Self::Truncated => write!(f, "unexpected end of .jonin_db"),
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in .jonin_db"),
            Self::InvalidData(msg) => write!(f, "invalid .jonin_db data: {msg}"),
        }
    }
}

impl std::error::Error for DbError {}

#[derive(Debug, Default)]
struct DbPathArena {
    text: String,
    ends: Vec<u32>,
    index: OnceLock<HashTable<DbPathId>>,
}

impl DbPathArena {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn path(&self, id: DbPathId) -> &str {
        let (start, end) = span_of(&self.ends, id as usize);
        &self.text[start..end]
    }

    fn build_index(bytes: &[u8], ends: &[u32]) -> HashTable<DbPathId> {
        let mut index = HashTable::with_capacity(ends.len());
        let mut start = 0usize;
        for (i, &end) in ends.iter().enumerate() {
            let end = end as usize;
            let h = hash_bytes(&bytes[start..end]);
            let id = i as DbPathId;
            index.insert_unique(h, id, |&existing| {
                let (s, e) = span_of(ends, existing as usize);
                hash_bytes(&bytes[s..e])
            });
            start = end;
        }
        index
    }

    fn get(&self, path: &str) -> Option<DbPathId> {
        let index = self
            .index
            .get_or_init(|| Self::build_index(self.text.as_bytes(), &self.ends));
        let h = hash_bytes(path.as_bytes());
        index.find(h, |&id| self.path(id) == path).copied()
    }

    fn intern(&mut self, path: &str) -> (DbPathId, bool) {
        if self.index.get().is_none() {
            let built = Self::build_index(self.text.as_bytes(), &self.ends);
            let _ = self.index.set(built);
        }
        let index = self.index.get_mut().expect("db path index initialized");
        let h = hash_bytes(path.as_bytes());
        if let Some(&id) = index.find(h, |&id| {
            let (s, e) = span_of(&self.ends, id as usize);
            self.text.as_bytes()[s..e] == *path.as_bytes()
        }) {
            return (id, false);
        }
        let id = u32::try_from(self.ends.len()).expect("db path count exceeds u32::MAX");
        self.text.push_str(path);
        let end = u32::try_from(self.text.len()).expect("db path arena exceeds 4 GiB");
        self.ends.push(end);
        let bytes = self.text.as_bytes();
        let ends = &self.ends;
        index.insert_unique(h, id, |&existing| {
            let (s, e) = span_of(ends, existing as usize);
            hash_bytes(&bytes[s..e])
        });
        (id, true)
    }

    fn from_raw(bytes: Vec<u8>, ends: Vec<u32>) -> Result<Self, DbError> {
        let text = String::from_utf8(bytes).map_err(|_| DbError::InvalidUtf8)?;
        let mut prev = 0usize;
        for &end in &ends {
            let end = end as usize;
            if end < prev || end > text.len() || !text.is_char_boundary(end) {
                return Err(DbError::InvalidData("invalid path arena offset"));
            }
            prev = end;
        }
        if prev != text.len() {
            return Err(DbError::InvalidData("trailing path arena bytes"));
        }

        Ok(Self {
            text,
            ends,
            index: OnceLock::new(),
        })
    }
}

fn span_of(ends: &[u32], index: usize) -> (usize, usize) {
    let start = index.checked_sub(1).map_or(0, |prev| ends[prev] as usize);
    let end = ends[index] as usize;
    (start, end)
}

fn hash_bytes(mut bytes: &[u8]) -> u64 {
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

/// Unified build database backed by an interned flat path arena so duplicate
/// discovered header paths are stored once as 4 byte `DbPathId` handles.
#[derive(Debug, Default)]
pub struct BuildDb {
    pub watchman_root: Option<String>,
    pub watchman_clock: Option<String>,
    pub extra_watchman_clocks: Vec<(String, String)>,
    paths: DbPathArena,
    file_states: Vec<Option<CachedFileState>>,
    file_state_count: usize,
    records: HashMap<DbPathId, BuildRecord>,
}

impl BuildDb {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn path_str(&self, id: DbPathId) -> &str {
        self.paths.path(id)
    }

    pub fn intern_path(&mut self, path: &str) -> DbPathId {
        let (id, inserted) = self.paths.intern(path);
        if inserted {
            self.file_states.push(None);
        }
        id
    }

    pub fn find_path(&self, path: &str) -> Option<DbPathId> {
        self.paths.get(path)
    }

    pub fn file_state_count(&self) -> usize {
        self.file_state_count
    }

    pub fn has_file_states(&self) -> bool {
        self.file_state_count > 0
    }

    pub fn get_file_state(&self, path: &str) -> Option<CachedFileState> {
        let id = self.paths.get(path)?;
        self.file_states.get(id as usize).copied().flatten()
    }

    pub fn set_file_state(&mut self, path: &str, state: CachedFileState) {
        let id = self.intern_path(path);
        let slot = &mut self.file_states[id as usize];
        if slot.is_none() {
            self.file_state_count += 1;
        }
        *slot = Some(state);
    }

    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    pub fn get_file_state_by_id(&self, id: DbPathId) -> Option<CachedFileState> {
        self.file_states.get(id as usize).copied().flatten()
    }

    pub fn set_file_state_by_id(&mut self, id: DbPathId, state: CachedFileState) {
        let slot = &mut self.file_states[id as usize];
        if slot.is_none() {
            self.file_state_count += 1;
        }
        *slot = Some(state);
    }

    pub fn remove_file_state_by_id(&mut self, id: DbPathId) {
        if let Some(slot) = self.file_states.get_mut(id as usize) {
            if slot.take().is_some() {
                self.file_state_count = self.file_state_count.saturating_sub(1);
            }
        }
    }

    pub fn remove_file_state(&mut self, path: &str) {
        if let Some(id) = self.paths.get(path) {
            self.remove_file_state_by_id(id);
        }
    }

    pub fn iter_file_states(&self) -> impl Iterator<Item = (&str, CachedFileState)> {
        self.file_states
            .iter()
            .enumerate()
            .filter_map(|(i, st)| st.map(|cached| (self.paths.path(i as DbPathId), cached)))
    }

    pub fn iter_file_states_with_ids(
        &self,
    ) -> impl Iterator<Item = (DbPathId, &str, CachedFileState)> {
        self.file_states.iter().enumerate().filter_map(|(i, st)| {
            let id = i as DbPathId;
            st.map(|cached| (id, self.paths.path(id), cached))
        })
    }

    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    pub fn get_record(&self, output: &str) -> Option<&BuildRecord> {
        let id = self.paths.get(output)?;
        self.records.get(&id)
    }

    pub fn get_record_by_id(&self, id: DbPathId) -> Option<&BuildRecord> {
        self.records.get(&id)
    }

    pub fn get_record_mut(&mut self, output: &str) -> Option<&mut BuildRecord> {
        let id = self.paths.get(output)?;
        self.records.get_mut(&id)
    }

    pub fn record_deps<'a>(&'a self, rec: &'a BuildRecord) -> impl Iterator<Item = &'a str> {
        rec.discovered_deps.iter().map(|&id| self.paths.path(id))
    }

    pub fn record_dep_ids<'a>(&self, rec: &'a BuildRecord) -> &'a [DbPathId] {
        &rec.discovered_deps
    }

    pub fn insert_record(&mut self, output: &str, record: BuildRecord) {
        let id = self.intern_path(output);
        self.records.insert(id, record);
    }

    pub fn insert_record_with_deps(
        &mut self,
        output: &str,
        mut record: BuildRecord,
        deps: &[String],
    ) {
        record.discovered_deps = deps.iter().map(|d| self.intern_path(d)).collect();
        self.insert_record(output, record);
    }

    pub fn remove_record(&mut self, output: &str) {
        if let Some(id) = self.paths.get(output) {
            self.records.remove(&id);
        }
    }

    pub fn iter_record_paths(&self) -> impl Iterator<Item = &str> {
        self.records.keys().map(|&id| self.paths.path(id))
    }

    pub fn iter_all_discovered_deps(&self) -> impl Iterator<Item = &str> {
        self.records
            .values()
            .flat_map(|rec| rec.discovered_deps.iter().map(|&id| self.paths.path(id)))
    }

    pub fn iter_all_discovered_dep_ids(&self) -> impl Iterator<Item = DbPathId> + '_ {
        self.records
            .values()
            .flat_map(|rec| rec.discovered_deps.iter().copied())
    }

    pub fn watchman_clock_for(&self, root: &str) -> Option<&str> {
        if self.watchman_root.as_deref() == Some(root) {
            return self.watchman_clock.as_deref();
        }
        self.extra_watchman_clocks
            .iter()
            .find(|(r, _)| r == root)
            .map(|(_, c)| c.as_str())
    }

    pub fn all_watchman_clocks(&self) -> Vec<(String, String)> {
        let mut out = Vec::with_capacity(1 + self.extra_watchman_clocks.len());
        if let (Some(r), Some(c)) = (&self.watchman_root, &self.watchman_clock) {
            out.push((r.clone(), c.clone()));
        }
        out.extend(self.extra_watchman_clocks.iter().cloned());
        out
    }

    pub fn set_watchman_clocks(&mut self, clocks: &[(String, String)]) {
        if let Some((root, clock)) = clocks.first() {
            self.watchman_root = Some(root.clone());
            self.watchman_clock = Some(clock.clone());
            self.extra_watchman_clocks = clocks[1..].to_vec();
        }
    }

    pub fn load_file(path: &Path) -> io::Result<Option<Result<Self, DbError>>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(Self::decode(&bytes))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn write_file(&self, path: &Path) -> io::Result<()> {
        Self::write_encoded(path, &self.encode())
    }

    pub fn write_encoded(path: &Path, encoded: &[u8]) -> io::Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, encoded)?;
        fs::rename(&tmp, path)
    }

    /// Seed `BuildDb` from existing stock `.ninja_log` and `.ninja_deps` logs.
    pub fn import_ninja_logs(&mut self, log: &NinjaLog, deps: Option<&NinjaDepsLog>) {
        for (output, entry) in &log.entries {
            let id = self.intern_path(output);
            let rec = self.records.entry(id).or_default();
            rec.command_hash = entry.command_hash;
            rec.output_mtime_nanos = if entry.mtime > 0 {
                ninja_mtime_to_unix_nanos(entry.mtime)
            } else {
                0
            };
            rec.duration_ms = entry.elapsed_ms();
        }
        if let Some(deps_log) = deps {
            let mut mapped_ids: Vec<DbPathId> = Vec::with_capacity(deps_log.paths.len());
            for p in &deps_log.paths {
                mapped_ids.push(self.intern_path(p));
            }
            for (&out_id, dep_rec) in &deps_log.deps_by_out {
                let db_out_id = mapped_ids[out_id as usize];
                let dep_ids: Vec<DbPathId> = dep_rec
                    .deps
                    .iter()
                    .map(|&id| mapped_ids[id as usize])
                    .collect();
                let rec = self.records.entry(db_out_id).or_default();
                rec.discovered_deps = dep_ids;
                if rec.output_mtime_nanos == 0 && dep_rec.mtime > 0 {
                    rec.output_mtime_nanos = ninja_mtime_to_unix_nanos(dep_rec.mtime);
                }
            }
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let total_deps: usize = self.records.values().map(|r| r.discovered_deps.len()).sum();
        let mut buf = Vec::with_capacity(
            DB_HEADER_BYTES
                + self.paths.text.len()
                + self.paths.ends.len() * 4
                + self.file_state_count * 24
                + self.records.len() * 48
                + total_deps * 4,
        );
        buf.extend_from_slice(&DB_MAGIC);
        buf.extend_from_slice(&DB_VERSION.to_le_bytes());

        write_opt_str(&mut buf, self.watchman_root.as_deref());
        write_opt_str(&mut buf, self.watchman_clock.as_deref());
        write_u32(&mut buf, self.extra_watchman_clocks.len() as u32);
        for (root, clock) in &self.extra_watchman_clocks {
            write_str(&mut buf, root);
            write_str(&mut buf, clock);
        }

        write_u32(&mut buf, self.paths.text.len() as u32);
        buf.extend_from_slice(self.paths.text.as_bytes());
        write_u32(&mut buf, self.paths.ends.len() as u32);
        for &end in &self.paths.ends {
            write_u32(&mut buf, end);
        }

        write_u32(&mut buf, self.file_state_count as u32);
        for (id, st) in self.file_states.iter().enumerate() {
            let Some(st) = *st else {
                continue;
            };
            write_u32(&mut buf, id as u32);
            let mut flags = u8::from(st.exists);
            if st.digest.is_some() {
                flags |= 1 << 1;
            }
            buf.push(flags);
            buf.extend_from_slice(&st.mtime_nanos.to_le_bytes());
            buf.extend_from_slice(&st.size.to_le_bytes());
            if let Some(digest) = st.digest {
                buf.extend_from_slice(&digest);
            }
        }

        let mut rec_ids: Vec<DbPathId> = self.records.keys().copied().collect();
        rec_ids.sort_unstable();
        write_u32(&mut buf, rec_ids.len() as u32);
        for id in rec_ids {
            let rec = &self.records[&id];
            write_u32(&mut buf, id);
            buf.extend_from_slice(&rec.hash.0.to_le_bytes());
            buf.extend_from_slice(&rec.command_hash.to_le_bytes());
            buf.extend_from_slice(&rec.output_mtime_nanos.to_le_bytes());
            write_u32(&mut buf, rec.duration_ms);
            buf.extend_from_slice(&rec.peak_rss_bytes.to_le_bytes());
            write_u32(&mut buf, rec.discovered_deps.len() as u32);
            for &dep_id in &rec.discovered_deps {
                write_u32(&mut buf, dep_id);
            }
        }

        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DbError> {
        let mut r = Reader::new(bytes);
        if r.take(8)? != DB_MAGIC {
            return Err(DbError::InvalidMagic);
        }
        let version = r.u32()?;
        if version != DB_VERSION {
            return Err(DbError::UnsupportedVersion(version));
        }

        let watchman_root = r.opt_string()?;
        let watchman_clock = r.opt_string()?;
        let extra_clock_count = r.u32()? as usize;
        let mut extra_watchman_clocks = Vec::with_capacity(extra_clock_count);
        for _ in 0..extra_clock_count {
            let root = r.string()?;
            let clock = r.string()?;
            extra_watchman_clocks.push((root, clock));
        }

        let path_bytes_len = r.u32()? as usize;
        let path_bytes = r.take(path_bytes_len)?.to_vec();
        let path_count = r.u32()? as usize;
        let ends_raw = r.take(path_count.checked_mul(4).ok_or(DbError::Truncated)?)?;
        let mut path_ends = Vec::with_capacity(path_count);
        for &chunk in ends_raw.as_chunks::<4>().0 {
            path_ends.push(u32::from_le_bytes(chunk));
        }
        let paths = DbPathArena::from_raw(path_bytes, path_ends)?;

        let file_count = r.u32()? as usize;
        let mut file_states = vec![None; paths.len()];
        let mut file_state_count = 0usize;
        for _ in 0..file_count {
            let id = r.u32()? as usize;
            if id >= paths.len() {
                return Err(DbError::InvalidData("file state path id out of bounds"));
            }
            let flags = r.u8()?;
            let exists = flags & 1 != 0;
            let has_digest = flags & (1 << 1) != 0;
            let mtime_nanos = r.i64()?;
            let size = r.u64()?;
            let digest = if has_digest {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(r.take(32)?);
                Some(arr)
            } else {
                None
            };
            if file_states[id].is_none() {
                file_state_count += 1;
            }
            file_states[id] = Some(CachedFileState {
                exists,
                mtime_nanos,
                size,
                digest,
            });
        }

        let rec_count = r.u32()? as usize;
        let mut records = HashMap::with_capacity(rec_count);
        for _ in 0..rec_count {
            let out_id = r.u32()?;
            if out_id as usize >= paths.len() {
                return Err(DbError::InvalidData("record path id out of bounds"));
            }
            let hash = BuildHash(r.u64()?);
            let command_hash = r.u64()?;
            let output_mtime_nanos = r.i64()?;
            let duration_ms = r.u32()?;
            let peak_rss_bytes = r.u64()?;
            let dep_count = r.u32()? as usize;
            let deps_raw = r.take(dep_count.checked_mul(4).ok_or(DbError::Truncated)?)?;
            let mut discovered_deps = Vec::with_capacity(dep_count);
            for &chunk in deps_raw.as_chunks::<4>().0 {
                let dep_id = u32::from_le_bytes(chunk);
                if dep_id as usize >= paths.len() {
                    return Err(DbError::InvalidData("dep path id out of bounds"));
                }
                discovered_deps.push(dep_id);
            }
            records.insert(
                out_id,
                BuildRecord {
                    hash,
                    command_hash,
                    output_mtime_nanos,
                    discovered_deps,
                    duration_ms,
                    peak_rss_bytes,
                },
            );
        }

        Ok(Self {
            watchman_root,
            watchman_clock,
            extra_watchman_clocks,
            paths,
            file_states,
            file_state_count,
            records,
        })
    }
}

/// Hash a command string using blake3 (truncated to 64 bits).
pub fn hash_command(command: &str) -> u64 {
    let digest = blake3::hash(command.as_bytes());
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 bytes"))
}

pub fn file_fingerprint(path: &str, st: CachedFileState) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hash_file_state(&mut hasher, path, st);
    let digest = hasher.finalize();
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// Compute an `n2` style build hash over command, outputs, and the fingerprints of all inputs.
pub fn compute_build_hash<'a>(
    command: &str,
    outputs: impl IntoIterator<Item = &'a str>,
    inputs: impl IntoIterator<Item = u64>,
    discovered_deps: impl IntoIterator<Item = u64>,
) -> BuildHash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cmd\0");
    hasher.update(&(command.len() as u64).to_le_bytes());
    hasher.update(command.as_bytes());

    hasher.update(b"out\0");
    for out in outputs {
        hasher.update(&(out.len() as u64).to_le_bytes());
        hasher.update(out.as_bytes());
    }

    hasher.update(b"in\0");
    for fingerprint in inputs {
        hasher.update(&fingerprint.to_le_bytes());
    }

    hasher.update(b"dep\0");
    for fingerprint in discovered_deps {
        hasher.update(&fingerprint.to_le_bytes());
    }

    let digest = hasher.finalize();
    BuildHash(u64::from_le_bytes(
        digest.as_bytes()[..8].try_into().expect("8 bytes"),
    ))
}

fn hash_file_state(hasher: &mut blake3::Hasher, path: &str, st: CachedFileState) {
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path.as_bytes());
    hasher.update(&[u8::from(st.exists)]);
    if let Some(digest) = st.digest {
        hasher.update(&[1]);
        hasher.update(&digest);
    } else {
        hasher.update(&[0]);
        hasher.update(&st.mtime_nanos.to_le_bytes());
        hasher.update(&st.size.to_le_bytes());
    }
}

fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    write_u32(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}

fn write_opt_str(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(v) => {
            buf.push(1);
            write_str(buf, v);
        }
        None => buf.push(0),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DbError> {
        let end = self.pos.checked_add(n).ok_or(DbError::Truncated)?;
        if end > self.bytes.len() {
            return Err(DbError::Truncated);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, DbError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DbError> {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(arr))
    }

    fn u64(&mut self) -> Result<u64, DbError> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(arr))
    }

    fn i64(&mut self) -> Result<i64, DbError> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(i64::from_le_bytes(arr))
    }

    fn string(&mut self) -> Result<String, DbError> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(ToOwned::to_owned)
            .map_err(|_| DbError::InvalidUtf8)
    }

    fn opt_string(&mut self) -> Result<Option<String>, DbError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.string()?)),
            _ => Err(DbError::Truncated),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::ninja_log::NinjaLogEntry;

    use super::*;

    #[test]
    fn build_db_roundtrip_and_migration() {
        let mut log = NinjaLog::new();
        log.record(NinjaLogEntry {
            start_ms: 10,
            end_ms: 510,
            mtime: 999,
            output: String::from("obj/a.o"),
            command_hash: 0x1234,
        });
        let mut deps = NinjaDepsLog::new();
        deps.record_deps("obj/a.o", 999, &["src/a.c", "src/a.h"]);

        let mut db = BuildDb::new();
        db.watchman_root = Some(String::from("D:/repo"));
        db.watchman_clock = Some(String::from("c:123:45"));
        db.set_file_state(
            "src/a.c",
            CachedFileState {
                exists: true,
                mtime_nanos: 1_000_000,
                size: 42,
                digest: Some([7u8; 32]),
            },
        );
        db.import_ninja_logs(&log, Some(&deps));

        let encoded = db.encode();
        let decoded = BuildDb::decode(&encoded).expect("decode db");
        assert_eq!(decoded.watchman_root.as_deref(), Some("D:/repo"));
        assert_eq!(decoded.watchman_clock.as_deref(), Some("c:123:45"));
        assert_eq!(
            decoded.get_file_state("src/a.c"),
            db.get_file_state("src/a.c")
        );
        let rec = decoded.get_record("obj/a.o").expect("migrated record");
        assert_eq!(rec.command_hash, 0x1234);
        assert_eq!(rec.duration_ms, 500);
        let dep_list: Vec<&str> = decoded.record_deps(rec).collect();
        assert_eq!(dep_list, vec!["src/a.c", "src/a.h"]);
    }

    #[test]
    fn build_db_write_file_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("jonin-db-write-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join(".jonin_db");

        let mut db = BuildDb::new();
        db.write_file(&path).expect("first write");
        db.watchman_root = Some(String::from("D:/repo"));
        db.write_file(&path).expect("second write");

        let loaded = BuildDb::load_file(&path)
            .expect("read")
            .expect("present")
            .expect("decode");
        assert_eq!(loaded.watchman_root.as_deref(), Some("D:/repo"));
        let names: Vec<_> = fs::read_dir(&dir)
            .expect("list")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(".jonin_db")]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_db_rejects_bad_header_and_truncation() {
        assert_eq!(
            BuildDb::decode(b"BADMAGIC1234").expect_err("bad magic"),
            DbError::InvalidMagic
        );
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(&DB_MAGIC);
        bad_ver.extend_from_slice(&(DB_VERSION + 1).to_le_bytes());
        assert_eq!(
            BuildDb::decode(&bad_ver).expect_err("bad version"),
            DbError::UnsupportedVersion(DB_VERSION + 1)
        );
        let valid = BuildDb::new().encode();
        assert_eq!(
            BuildDb::decode(&valid[..valid.len() - 1]).expect_err("truncated"),
            DbError::Truncated
        );
    }

    #[test]
    fn build_hash_detects_backward_mtime_and_supports_digest_early_cutoff() {
        let s1 = CachedFileState {
            exists: true,
            mtime_nanos: 200,
            size: 10,
            digest: None,
        };
        let s_older = CachedFileState {
            exists: true,
            mtime_nanos: 100,
            size: 10,
            digest: None,
        };
        let hash = |st| compute_build_hash("cc -c a.c", ["a.o"], [file_fingerprint("a.c", st)], []);
        let h1 = hash(s1);
        let h_older = hash(s_older);
        assert_ne!(h1, h_older);

        let d1 = CachedFileState {
            exists: true,
            mtime_nanos: 100,
            size: 10,
            digest: Some([3u8; 32]),
        };
        let d2 = CachedFileState {
            exists: true,
            mtime_nanos: 999,
            size: 10,
            digest: Some([3u8; 32]),
        };
        assert_eq!(hash(d1), hash(d2));
    }
}
