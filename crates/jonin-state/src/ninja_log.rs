use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use hashbrown::HashMap;

pub const LOG_VERSION_5: u32 = 5;
pub const LOG_VERSION_6: u32 = 6;
const HEADER_PREFIX: &str = "# ninja log v";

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
            Some(LOG_VERSION_5 | LOG_VERSION_6) => {}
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
        for line in lines {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(entry) = parse_log_line(line) {
                entries.insert(entry.output.clone(), entry);
            }
        }

        Ok((Self { entries }, LogLoadStatus::Loaded))
    }

    pub fn lookup(&self, output: &str) -> Option<&NinjaLogEntry> {
        self.entries.get(output)
    }

    pub fn record(&mut self, entry: NinjaLogEntry) {
        self.entries.insert(entry.output.clone(), entry);
    }

    pub fn write_all(&self, path: &Path) -> io::Result<()> {
        let mut out = BufWriter::new(File::create(path)?);
        writeln!(out, "{HEADER_PREFIX}{LOG_VERSION_6}")?;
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
}
