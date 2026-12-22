use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use hashbrown::HashMap;

pub const LOG_VERSION_5: u32 = 5;
pub const LOG_VERSION_6: u32 = 6;
pub const LOG_VERSION_7: u32 = 7;
pub const LOG_VERSION_8: u32 = 8;
const HEADER_PREFIX: &str = "# ninja log v";
const MIN_COMPACTION_ENTRIES: usize = 100;
const COMPACTION_RATIO: usize = 3;

/// Stock Ninja v7/v8 `rapidhash` command hash.
pub fn ninja_command_hash(command: &str) -> u64 {
    const RAPID_SEED: u64 = 0xbdd8_9aa9_8270_4029;
    const S0: u64 = 0x2d35_8dcc_aa6c_78a5;
    const S1: u64 = 0x8bb8_4b93_962e_acc9;
    const S2: u64 = 0x4b33_a62e_d433_d4a3;

    #[inline]
    fn mum(a: u64, b: u64) -> (u64, u64) {
        let r = u128::from(a) * u128::from(b);
        (r as u64, (r >> 64) as u64)
    }

    #[inline]
    fn mix(a: u64, b: u64) -> u64 {
        let (lo, hi) = mum(a, b);
        lo ^ hi
    }

    #[inline]
    fn read64(p: &[u8]) -> u64 {
        u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]])
    }

    #[inline]
    fn read32(p: &[u8]) -> u64 {
        u64::from(u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
    }

    let bytes = command.as_bytes();
    let len = bytes.len();
    let mut seed = RAPID_SEED ^ mix(RAPID_SEED ^ S0, S1) ^ (len as u64);

    let (a, b) = if len <= 16 {
        if len >= 4 {
            let plast = len - 4;
            let a = (read32(bytes) << 32) | read32(&bytes[plast..]);
            let delta = (len & 0x18) >> (len >> 3);
            let b = (read32(&bytes[delta..]) << 32) | read32(&bytes[plast - delta..]);
            (a, b)
        } else if len > 0 {
            let a = (u64::from(bytes[0]) << 56)
                | (u64::from(bytes[len >> 1]) << 32)
                | u64::from(bytes[len - 1]);
            (a, 0)
        } else {
            (0, 0)
        }
    } else {
        let mut p = bytes;
        let mut i = len;
        if i > 48 {
            let mut see1 = seed;
            let mut see2 = seed;
            while i >= 48 {
                seed = mix(read64(p) ^ S0, read64(&p[8..]) ^ seed);
                see1 = mix(read64(&p[16..]) ^ S1, read64(&p[24..]) ^ see1);
                see2 = mix(read64(&p[32..]) ^ S2, read64(&p[40..]) ^ see2);
                p = &p[48..];
                i -= 48;
            }
            seed ^= see1 ^ see2;
        }
        if i > 16 {
            seed = mix(read64(p) ^ S2, read64(&p[8..]) ^ seed ^ S1);
            if i > 32 {
                seed = mix(read64(&p[16..]) ^ S2, read64(&p[24..]) ^ seed);
            }
        }
        (read64(&bytes[len - 16..]), read64(&bytes[len - 8..]))
    };

    let (lo, hi) = mum(a ^ S1, b ^ seed);
    mix(lo ^ S0 ^ (len as u64), hi ^ S1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NinjaLogEntry {
    pub start_ms: u32,
    pub end_ms: u32,
    pub mtime: i64,
    pub output: String,
    pub command_hash: u64,
}

impl NinjaLogEntry {
    pub fn elapsed_ms(&self) -> u32 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLoadStatus {
    Loaded,
    NotFound,
    UnsupportedVersion(u32),
}

#[derive(Debug, Default)]
pub struct NinjaLog {
    pub entries: HashMap<String, NinjaLogEntry>,
    pub loaded_entries: usize,
}

impl NinjaLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(path: &Path, delete_invalid_log: bool) -> io::Result<(Self, LogLoadStatus)> {
        let content = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok((Self::new(), LogLoadStatus::NotFound));
            }
            Err(err) => return Err(err),
        };

        let mut lines = content.lines();
        let Some(first) = lines.next() else {
            return Ok((Self::new(), LogLoadStatus::Loaded));
        };

        let version = first
            .strip_prefix(HEADER_PREFIX)
            .and_then(|v| v.trim().parse::<u32>().ok());
        match version {
            Some(LOG_VERSION_5..=LOG_VERSION_8) => {}
            Some(other) => {
                if delete_invalid_log {
                    let _ = fs::remove_file(path);
                }
                return Ok((Self::new(), LogLoadStatus::UnsupportedVersion(other)));
            }
            None => {
                if delete_invalid_log {
                    let _ = fs::remove_file(path);
                }
                return Ok((Self::new(), LogLoadStatus::UnsupportedVersion(0)));
            }
        }

        let mut entries = HashMap::new();
        let mut loaded_entries = 0;
        for line in lines {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(entry) = parse_log_line(line) {
                entries.insert(entry.output.clone(), entry);
                loaded_entries += 1;
            }
        }

        let log = Self {
            entries,
            loaded_entries,
        };
        Ok((log, LogLoadStatus::Loaded))
    }

    pub fn recompact_if_bloated(path: &Path) -> io::Result<bool> {
        let (log, status) = Self::load(path, false)?;
        let bloated = status == LogLoadStatus::Loaded
            && log.loaded_entries > MIN_COMPACTION_ENTRIES
            && log.loaded_entries > log.entries.len() * COMPACTION_RATIO;
        if bloated {
            log.write_all_v7(path)?;
        }
        Ok(bloated)
    }

    pub fn lookup(&self, output: &str) -> Option<&NinjaLogEntry> {
        self.entries.get(output)
    }

    pub fn record(&mut self, entry: NinjaLogEntry) {
        self.entries.insert(entry.output.clone(), entry);
    }

    pub fn write_all_v7(&self, path: &Path) -> io::Result<()> {
        let mut out = BufWriter::new(File::create(path)?);
        writeln!(out, "{HEADER_PREFIX}{LOG_VERSION_7}")?;
        let mut sorted: Vec<&NinjaLogEntry> = self.entries.values().collect();
        sorted.sort_by(|a, b| a.output.cmp(&b.output));
        for entry in sorted {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{:x}",
                entry.start_ms, entry.end_ms, entry.mtime, entry.output, entry.command_hash
            )?;
        }
        out.flush()
    }

    pub fn append_entry(path: &Path, entry: &NinjaLogEntry) -> io::Result<()> {
        let needs_header = !path.exists() || fs::metadata(path)?.len() == 0;
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let mut out = BufWriter::new(file);
        if needs_header {
            writeln!(out, "{HEADER_PREFIX}{LOG_VERSION_6}")?;
        }
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{:x}",
            entry.start_ms, entry.end_ms, entry.mtime, entry.output, entry.command_hash
        )?;
        out.flush()
    }

    /// Append v7 log entries without rewriting an existing v7 log.
    /// Falls back to a full rewrite if the existing log uses another version.
    pub fn append_entries_v7(path: &Path, entries: &[NinjaLogEntry]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let expected_header = format!("{HEADER_PREFIX}{LOG_VERSION_7}");
        let mut can_append = false;
        let mut needs_header = false;
        match File::open(path) {
            Ok(mut f) => {
                let mut head = [0u8; 32];
                let n = f.read(&mut head)?;
                if n == 0 {
                    can_append = true;
                    needs_header = true;
                } else if let Ok(text) = std::str::from_utf8(&head[..n]) {
                    let first_line = text.lines().next().unwrap_or("");
                    if first_line == expected_header {
                        can_append = true;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                can_append = true;
                needs_header = true;
            }
            Err(err) => return Err(err),
        }

        if can_append {
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            let mut out = BufWriter::new(file);
            if needs_header {
                writeln!(out, "{expected_header}")?;
            }
            for entry in entries {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{:x}",
                    entry.start_ms, entry.end_ms, entry.mtime, entry.output, entry.command_hash
                )?;
            }
            return out.flush();
        }

        let mut log = Self::load(path, true).map(|(l, _)| l).unwrap_or_default();
        for entry in entries {
            log.record(entry.clone());
        }
        log.write_all_v7(path)
    }
}

fn parse_log_line(line: &str) -> Option<NinjaLogEntry> {
    let mut parts = line.split('\t');
    let start_ms = parts.next()?.parse::<u32>().ok()?;
    let end_ms = parts.next()?.parse::<u32>().ok()?;
    let mtime = parts.next()?.parse::<i64>().ok()?;
    let output = parts.next()?.to_owned();
    let hash_str = parts.next()?.trim();
    let command_hash = u64::from_str_radix(hash_str, 16).ok()?;
    Some(NinjaLogEntry {
        start_ms,
        end_ms,
        mtime,
        output,
        command_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("jonin-state-log-{}-{name}", std::process::id()))
    }

    #[test]
    fn ninja_log_recompacts_only_a_bloated_log() {
        let path = temp_path("bloat");
        let _ = fs::remove_file(&path);
        let entry = |end_ms: u32| NinjaLogEntry {
            start_ms: 0,
            end_ms,
            mtime: 1,
            output: String::from("a.o"),
            command_hash: 1,
        };
        let entries: Vec<NinjaLogEntry> = (1..=100).map(entry).collect();
        NinjaLog::append_entries_v7(&path, &entries).expect("append");
        assert!(!NinjaLog::recompact_if_bloated(&path).expect("small log"));

        NinjaLog::append_entries_v7(&path, &[entry(101)]).expect("append");
        assert!(NinjaLog::recompact_if_bloated(&path).expect("bloated log"));
        let (log, _) = NinjaLog::load(&path, false).expect("load");
        assert_eq!((log.loaded_entries, log.entries["a.o"].end_ms), (1, 101));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ninja_command_hash_matches_stock_ninja() {
        assert_eq!(
            ninja_command_hash("cmd /c echo hi > a.o"),
            0x5f04_7e4e_28e7_13ff
        );
        // Exercise the >48-byte loop where the remaining tail is <16 bytes.
        let long_58 = "a".repeat(58);
        assert_ne!(ninja_command_hash(&long_58), 0);
        let long_120 = "b".repeat(120);
        assert_ne!(ninja_command_hash(&long_120), 0);
    }

    #[test]
    fn ninja_log_roundtrip_and_latest_wins() {
        let path = temp_path("roundtrip.log");
        let _ = fs::remove_file(&path);

        let e1 = NinjaLogEntry {
            start_ms: 10,
            end_ms: 50,
            mtime: 1000,
            output: String::from("a.o"),
            command_hash: 0xdead_beef,
        };
        let e2 = NinjaLogEntry {
            start_ms: 100,
            end_ms: 350,
            mtime: 2000,
            output: String::from("a.o"),
            command_hash: 0xcafe_babe,
        };
        NinjaLog::append_entry(&path, &e1).expect("append e1");
        NinjaLog::append_entry(&path, &e2).expect("append e2");

        let (loaded, status) = NinjaLog::load(&path, true).expect("load log");
        assert_eq!(status, LogLoadStatus::Loaded);
        assert_eq!(loaded.lookup("a.o"), Some(&e2));
        assert_eq!(loaded.lookup("a.o").expect("e2").elapsed_ms(), 250);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ninja_log_preserves_invalid_seed_when_delete_disabled() {
        let path = temp_path("seed_invalid.log");
        fs::write(&path, "# ninja log v99\n0\t1\t0\ta.o\t1\n").expect("write invalid seed");

        let (_, status) = NinjaLog::load(&path, false).expect("load invalid seed");
        assert_eq!(status, LogLoadStatus::UnsupportedVersion(99));
        assert!(path.exists());

        let (_, status2) = NinjaLog::load(&path, true).expect("load and delete invalid");
        assert_eq!(status2, LogLoadStatus::UnsupportedVersion(99));
        assert!(!path.exists());
    }

    #[test]
    fn ninja_log_append_entries_v7_roundtrip() {
        let path = temp_path("append_v7.log");
        let _ = fs::remove_file(&path);
        let e1 = NinjaLogEntry {
            start_ms: 0,
            end_ms: 20,
            mtime: 100,
            output: String::from("a.o"),
            command_hash: 0x1111,
        };
        let e2 = NinjaLogEntry {
            start_ms: 20,
            end_ms: 55,
            mtime: 200,
            output: String::from("b.o"),
            command_hash: 0x2222,
        };
        NinjaLog::append_entries_v7(&path, std::slice::from_ref(&e1)).expect("append first");
        NinjaLog::append_entries_v7(&path, std::slice::from_ref(&e2)).expect("append second");
        assert_eq!(
            fs::read_to_string(&path).expect("read log"),
            "# ninja log v7\n0\t20\t100\ta.o\t1111\n20\t55\t200\tb.o\t2222\n"
        );

        let (loaded, status) = NinjaLog::load(&path, true).expect("load");
        assert_eq!(status, LogLoadStatus::Loaded);
        assert_eq!(loaded.lookup("a.o"), Some(&e1));
        assert_eq!(loaded.lookup("b.o"), Some(&e2));
        let _ = fs::remove_file(&path);
    }
}
