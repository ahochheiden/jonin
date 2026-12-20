use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use hashbrown::HashMap;

pub const DEPS_MAGIC: &[u8; 12] = b"# ninjadeps\n";
pub const DEPS_VERSION_4: u32 = 4;
pub const DEPS_HEADER_BYTES: usize = 16;
const RECORD_IS_DEPS_BIT: u32 = 1 << 31;
const RECORD_SIZE_MASK: u32 = !RECORD_IS_DEPS_BIT;
const MAX_RECORD_BYTES: usize = 512 * 1024;
const DEPS_FIXED_FIELDS_BYTES: usize = 12;
const MIN_COMPACTION_RECORDS: usize = 1000;
const COMPACTION_RATIO: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepsLogError {
    InvalidMagic,
    UnsupportedVersion(u32),
    CorruptRecord(&'static str),
}

impl fmt::Display for DepsLogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "invalid .ninja_deps header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported .ninja_deps version {v}"),
            Self::CorruptRecord(msg) => write!(f, "corrupt .ninja_deps record: {msg}"),
        }
    }
}

impl std::error::Error for DepsLogError {}

const WINDOWS_UNIX_EPOCH_100NS: i64 = 116_444_736_000_000_000;
const NINJA_WINDOWS_EPOCH_100NS: i64 = 126_227_704_000_000_000;
const NINJA_UNIX_DELTA_100NS: i64 = NINJA_WINDOWS_EPOCH_100NS - WINDOWS_UNIX_EPOCH_100NS;

/// Convert Unix epoch nanoseconds to stock Ninja's platform timestamp (Windows
/// `FILETIME - 126227704000000000` in 100ns ticks on Windows, Unix nanoseconds on POSIX).
pub fn unix_nanos_to_ninja_mtime(unix_nanos: i64) -> i64 {
    if cfg!(windows) {
        (unix_nanos / 100).saturating_sub(NINJA_UNIX_DELTA_100NS)
    } else {
        unix_nanos
    }
}

pub fn ninja_mtime_to_unix_nanos(ninja_mtime: i64) -> i64 {
    if cfg!(windows) {
        ninja_mtime
            .saturating_add(NINJA_UNIX_DELTA_100NS)
            .saturating_mul(100)
    } else {
        ninja_mtime
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepsRecord {
    pub mtime: i64,
    pub deps: Vec<u32>,
}

#[derive(Debug, Default)]
pub struct NinjaDepsLog {
    pub paths: Vec<String>,
    path_ids: HashMap<String, u32>,
    pub deps_by_out: HashMap<u32, DepsRecord>,
    pub decoded_records: usize,
}

impl NinjaDepsLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern_path(&mut self, path: &str) -> u32 {
        if let Some(&id) = self.path_ids.get(path) {
            return id;
        }
        let id = u32::try_from(self.paths.len()).expect("deps log path count exceeds u32::MAX");
        self.paths.push(path.to_owned());
        self.path_ids.insert(path.to_owned(), id);
        id
    }

    pub fn record_deps(&mut self, out_path: &str, mtime: i64, dep_paths: &[&str]) {
        let out_id = self.intern_path(out_path);
        let deps = dep_paths.iter().map(|p| self.intern_path(p)).collect();
        self.deps_by_out.insert(out_id, DepsRecord { mtime, deps });
    }

    pub fn deps_for_output(&self, out_path: &str) -> Option<(i64, Vec<&str>)> {
        let &out_id = self.path_ids.get(out_path)?;
        let rec = self.deps_by_out.get(&out_id)?;
        let names = rec
            .deps
            .iter()
            .map(|&id| self.paths[id as usize].as_str())
            .collect();
        Some((rec.mtime, names))
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(DEPS_HEADER_BYTES + self.paths.len() * 32);
        buf.extend_from_slice(DEPS_MAGIC);
        buf.extend_from_slice(&DEPS_VERSION_4.to_le_bytes());

        for (i, path) in self.paths.iter().enumerate() {
            encode_path_record(&mut buf, i as u32, path);
        }

        let mut outs: Vec<u32> = self.deps_by_out.keys().copied().collect();
        outs.sort_unstable();
        for out_id in outs {
            let rec = &self.deps_by_out[&out_id];
            encode_deps_record(&mut buf, out_id, rec.mtime, &rec.deps);
        }

        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DepsLogError> {
        if bytes.len() < DEPS_HEADER_BYTES || &bytes[..12] != DEPS_MAGIC {
            return Err(DepsLogError::InvalidMagic);
        }
        let version = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if version != DEPS_VERSION_4 {
            return Err(DepsLogError::UnsupportedVersion(version));
        }

        let mut log = Self::new();
        let mut pos = DEPS_HEADER_BYTES;
        while pos + 4 <= bytes.len() {
            let size_word =
                u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
            pos += 4;
            let is_deps = size_word & RECORD_IS_DEPS_BIT != 0;
            let size = (size_word & RECORD_SIZE_MASK) as usize;
            if size % 4 != 0 || size > MAX_RECORD_BYTES || pos + size > bytes.len() {
                return Err(DepsLogError::CorruptRecord("invalid record size"));
            }
            let payload = &bytes[pos..pos + size];
            pos += size;

            if is_deps {
                if size < DEPS_FIXED_FIELDS_BYTES {
                    return Err(DepsLogError::CorruptRecord("deps record too short"));
                }
                let out_id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                if out_id as usize >= log.paths.len() {
                    return Err(DepsLogError::CorruptRecord("output path id out of bounds"));
                }
                let mtime_lo = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                let mtime_hi =
                    u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
                let mtime = (u64::from(mtime_lo) | (u64::from(mtime_hi) << 32)) as i64;
                let mut deps = Vec::with_capacity((size - DEPS_FIXED_FIELDS_BYTES) / 4);
                for &chunk in payload[DEPS_FIXED_FIELDS_BYTES..].as_chunks::<4>().0 {
                    let dep_id = u32::from_le_bytes(chunk);
                    if dep_id as usize >= log.paths.len() {
                        return Err(DepsLogError::CorruptRecord("dep path id out of bounds"));
                    }
                    deps.push(dep_id);
                }
                log.deps_by_out.insert(out_id, DepsRecord { mtime, deps });
                log.decoded_records += 1;
            } else {
                if size < 4 {
                    return Err(DepsLogError::CorruptRecord("path record too short"));
                }
                let expected_id = log.paths.len() as u32;
                let checksum = u32::from_le_bytes([
                    payload[size - 4],
                    payload[size - 3],
                    payload[size - 2],
                    payload[size - 1],
                ]);
                if checksum != !expected_id {
                    return Err(DepsLogError::CorruptRecord("path checksum mismatch"));
                }
                let mut text_end = size - 4;
                while text_end > 0 && payload[text_end - 1] == 0 {
                    text_end -= 1;
                }
                let path = std::str::from_utf8(&payload[..text_end])
                    .map_err(|_| DepsLogError::CorruptRecord("invalid UTF-8 in path"))?;
                log.intern_path(path);
            }
        }

        if pos != bytes.len() {
            return Err(DepsLogError::CorruptRecord("trailing bytes"));
        }

        Ok(log)
    }

    fn is_bloated(&self) -> bool {
        self.decoded_records > MIN_COMPACTION_RECORDS
            && self.decoded_records > self.deps_by_out.len() * COMPACTION_RATIO
    }

    fn compacted(&self) -> Self {
        let mut compact = Self::new();
        let mut outs: Vec<u32> = self.deps_by_out.keys().copied().collect();
        outs.sort_unstable();
        for out_id in outs {
            let rec = &self.deps_by_out[&out_id];
            let deps: Vec<&str> = rec
                .deps
                .iter()
                .map(|&id| self.paths[id as usize].as_str())
                .collect();
            compact.record_deps(&self.paths[out_id as usize], rec.mtime, &deps);
        }
        compact
    }

    pub fn load_file(path: &Path) -> io::Result<Option<Result<Self, DepsLogError>>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(Self::decode(&bytes))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn write_file(&self, path: &Path) -> io::Result<()> {
        fs::write(path, self.encode())
    }

    /// Append new dependency records to an existing v4 `.ninja_deps` file,
    /// or write a fresh file if missing or corrupt.
    pub fn append_updates(path: &Path, updates: &[(String, i64, Vec<String>)]) -> io::Result<()> {
        DepsLogAppender::new(path.to_path_buf()).append(updates)
    }
}

#[derive(Debug)]
pub struct DepsLogAppender {
    path: PathBuf,
    log: Option<NinjaDepsLog>,
}

impl DepsLogAppender {
    pub fn new(path: PathBuf) -> Self {
        Self { path, log: None }
    }

    pub fn append(&mut self, updates: &[(String, i64, Vec<String>)]) -> io::Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let loaded = match self.log.take() {
            Some(log) => Some(log),
            None => NinjaDepsLog::load_file(&self.path)
                .ok()
                .flatten()
                .and_then(Result::ok),
        };
        let Some(mut log) = loaded else {
            let mut fresh = NinjaDepsLog::new();
            for (out_path, mtime, deps) in updates {
                let refs: Vec<&str> = deps.iter().map(String::as_str).collect();
                fresh.record_deps(out_path, *mtime, &refs);
            }
            fresh.write_file(&self.path)?;
            fresh.deps_by_out = HashMap::new();
            self.log = Some(fresh);
            return Ok(());
        };
        if log.is_bloated() {
            log = log.compacted();
            log.write_file(&self.path)?;
        }
        log.deps_by_out = HashMap::new();
        log.decoded_records = 0;

        let prev_paths = log.paths.len();
        let mut record_buf = Vec::new();
        let mut dep_records: Vec<(u32, i64, Vec<u32>)> = Vec::with_capacity(updates.len());
        for (out_path, mtime, deps) in updates {
            let out_id = log.intern_path(out_path);
            let dep_ids: Vec<u32> = deps.iter().map(|d| log.intern_path(d)).collect();
            dep_records.push((out_id, *mtime, dep_ids));
        }
        for (id, p) in log.paths.iter().enumerate().skip(prev_paths) {
            encode_path_record(&mut record_buf, id as u32, p);
        }
        for (out_id, mtime, dep_ids) in &dep_records {
            encode_deps_record(&mut record_buf, *out_id, *mtime, dep_ids);
        }
        let mut file = fs::OpenOptions::new().append(true).open(&self.path)?;
        file.write_all(&record_buf)?;
        self.log = Some(log);
        Ok(())
    }
}

fn encode_path_record(buf: &mut Vec<u8>, id: u32, path: &str) {
    let raw = path.as_bytes();
    let padded_len = (raw.len() + 3) & !3;
    let payload_len = (padded_len + 4) as u32;
    buf.extend_from_slice(&payload_len.to_le_bytes());
    buf.extend_from_slice(raw);
    buf.resize(buf.len() + (padded_len - raw.len()), 0);
    buf.extend_from_slice(&(!id).to_le_bytes());
}

fn encode_deps_record(buf: &mut Vec<u8>, out_id: u32, mtime: i64, deps: &[u32]) {
    let payload_len = (DEPS_FIXED_FIELDS_BYTES + deps.len() * 4) as u32;
    let header = payload_len | RECORD_IS_DEPS_BIT;
    buf.extend_from_slice(&header.to_le_bytes());
    buf.extend_from_slice(&out_id.to_le_bytes());
    let mtime_bits = mtime as u64;
    buf.extend_from_slice(&(mtime_bits as u32).to_le_bytes());
    buf.extend_from_slice(&((mtime_bits >> 32) as u32).to_le_bytes());
    for &dep in deps {
        buf.extend_from_slice(&dep.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deps_log_appender_compacts_a_bloated_log() {
        let path = std::env::temp_dir().join(format!("jonin-deps-bloat-{}", std::process::id()));
        let mut log = NinjaDepsLog::new();
        log.record_deps("a.o", 1, &["a.h"]);
        let mut bytes = log.encode();
        for mtime in 2..=1001 {
            encode_deps_record(&mut bytes, 0, mtime, &[1]);
        }
        fs::write(&path, &bytes).expect("write bloated log");

        let update = (String::from("b.o"), 7, vec![String::from("a.h")]);
        DepsLogAppender::new(path.clone())
            .append(&[update])
            .expect("append");

        let compact = NinjaDepsLog::load_file(&path)
            .expect("read")
            .expect("exists")
            .expect("decode");
        assert_eq!(compact.decoded_records, 2);
        assert_eq!(compact.deps_for_output("a.o"), Some((1001, vec!["a.h"])));
        assert_eq!(compact.deps_for_output("b.o"), Some((7, vec!["a.h"])));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn deps_log_v4_roundtrip() {
        let mut log = NinjaDepsLog::new();
        log.record_deps(
            "obj/a.o",
            1_700_000_000_123,
            &["src/a.c", "src/a.h", "inc/x.h"],
        );
        log.record_deps("obj/b.o", 1_700_000_000_456, &["src/b.c", "inc/x.h"]);

        let encoded = log.encode();
        let decoded = NinjaDepsLog::decode(&encoded).expect("decode deps log");
        assert_eq!(
            decoded.deps_for_output("obj/a.o"),
            Some((1_700_000_000_123, vec!["src/a.c", "src/a.h", "inc/x.h"]))
        );
        assert_eq!(
            decoded.deps_for_output("obj/b.o"),
            Some((1_700_000_000_456, vec!["src/b.c", "inc/x.h"]))
        );
    }

    #[test]
    fn deps_log_rejects_bad_header_version_and_checksum() {
        assert_eq!(
            NinjaDepsLog::decode(b"bad header bytes").expect_err("bad magic"),
            DepsLogError::InvalidMagic
        );

        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(DEPS_MAGIC);
        bad_ver.extend_from_slice(&3u32.to_le_bytes());
        assert_eq!(
            NinjaDepsLog::decode(&bad_ver).expect_err("v3 unsupported"),
            DepsLogError::UnsupportedVersion(3)
        );

        let mut log = NinjaDepsLog::new();
        log.record_deps("a.o", 1, &["a.c"]);
        let mut corrupt = log.encode();
        let checksum_offset = DEPS_HEADER_BYTES + 4 + 4;
        corrupt[checksum_offset] ^= 0xff;
        assert_eq!(
            NinjaDepsLog::decode(&corrupt).expect_err("bad checksum"),
            DepsLogError::CorruptRecord("path checksum mismatch")
        );
    }

    #[test]
    fn deps_log_appender_reuses_loaded_paths() {
        let path =
            std::env::temp_dir().join(format!("jonin-state-deps-appender-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let update = |out: &str, mtime, deps: &[&str]| {
            (
                out.to_owned(),
                mtime,
                deps.iter().map(|&d| d.to_owned()).collect::<Vec<_>>(),
            )
        };

        let mut appender = DepsLogAppender::new(path.clone());
        appender
            .append(&[update("a.o", 100, &["a.c", "a.h"])])
            .expect("first append");
        appender
            .append(&[update("b.o", 200, &["b.c", "a.h"])])
            .expect("second append");
        appender
            .append(&[update("a.o", 300, &["a.c", "c.h"])])
            .expect("third append");

        let loaded = NinjaDepsLog::load_file(&path)
            .expect("read")
            .expect("present")
            .expect("decode");
        assert_eq!(
            loaded.deps_for_output("a.o"),
            Some((300, vec!["a.c", "c.h"]))
        );
        assert_eq!(
            loaded.deps_for_output("b.o"),
            Some((200, vec!["b.c", "a.h"]))
        );
        assert_eq!(loaded.paths, ["a.o", "a.c", "a.h", "b.o", "b.c", "c.h"]);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn deps_log_append_updates_roundtrip() {
        let path =
            std::env::temp_dir().join(format!("jonin-state-deps-append-{}", std::process::id()));
        let _ = fs::remove_file(&path);

        NinjaDepsLog::append_updates(
            &path,
            &[(
                String::from("a.o"),
                100,
                vec![String::from("a.c"), String::from("a.h")],
            )],
        )
        .expect("append initial");

        NinjaDepsLog::append_updates(
            &path,
            &[
                (
                    String::from("a.o"),
                    200,
                    vec![String::from("a.c"), String::from("b.h")],
                ),
                (String::from("b.o"), 200, vec![String::from("b.c")]),
            ],
        )
        .expect("append update");

        let loaded = NinjaDepsLog::load_file(&path)
            .expect("read")
            .expect("present")
            .expect("decode");
        assert_eq!(
            loaded.deps_for_output("a.o"),
            Some((200, vec!["a.c", "b.h"]))
        );
        assert_eq!(loaded.deps_for_output("b.o"), Some((200, vec!["b.c"])));
        let _ = fs::remove_file(&path);
    }
}
