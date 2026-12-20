use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::{Digest, FileState};

const PARALLEL_STAT_THRESHOLD: usize = 64;

pub fn system_time_to_nanos(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => {
            let nanos = i128::try_from(before.duration().as_nanos()).unwrap_or(i128::MAX);
            i64::try_from(-nanos).unwrap_or(i64::MIN)
        }
    }
}

pub fn stat_path(path: &Path) -> io::Result<FileState> {
    #[cfg(windows)]
    {
        if let Some(st) = win::try_stat_fast(path) {
            return Ok(st);
        }
    }
    stat_path_std(path)
}

fn stat_path_std(path: &Path) -> io::Result<FileState> {
    match fs::metadata(path) {
        Ok(meta) => {
            let mtime_nanos = meta.modified().map_or(0, system_time_to_nanos);
            Ok(FileState {
                exists: true,
                mtime_nanos,
                size: meta.len(),
                digest: None,
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(FileState {
            exists: false,
            mtime_nanos: 0,
            size: 0,
            digest: None,
        }),
        Err(err) => Err(err),
    }
}

pub fn digest_path(path: &Path) -> io::Result<Option<Digest>> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(Some(Digest(*hasher.finalize().as_bytes())))
}

pub fn stat_batch(base_dir: &Path, paths: &[&str]) -> Vec<FileState> {
    #[cfg(windows)]
    {
        if paths.len() >= 32 {
            return win::stat_batch_by_dir(base_dir, paths);
        }
    }

    let stat_one = |rel: &&str| {
        let p = Path::new(rel);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        stat_path(&full).unwrap_or_default()
    };

    if paths.len() >= PARALLEL_STAT_THRESHOLD {
        paths.par_iter().map(stat_one).collect()
    } else {
        paths.iter().map(stat_one).collect()
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use hashbrown::HashMap;
    use rayon::prelude::*;

    use super::{stat_path_std, FileState};

    const MAX_PATH: usize = 260;
    const STACK_UTF16_LIMIT: usize = 240;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const GET_FILE_EX_INFO_STANDARD: i32 = 0;
    const FIND_EX_INFO_BASIC: i32 = 1;
    const FIND_EX_SEARCH_NAME_MATCH: i32 = 0;
    const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_DIRECTORY: u32 = 267;
    const INVALID_HANDLE_VALUE: isize = -1;
    const WINDOWS_UNIX_EPOCH_100NS: i128 = 116_444_736_000_000_000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Win32FileAttributeData {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        file_size_high: u32,
        file_size_low: u32,
    }

    #[repr(C)]
    struct Win32FindDataW {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        file_size_high: u32,
        file_size_low: u32,
        reserved0: u32,
        reserved1: u32,
        file_name: [u16; MAX_PATH],
        alternate_file_name: [u16; 14],
    }

    extern "system" {
        fn GetFileAttributesExW(
            file_name: *const u16,
            info_level: i32,
            file_info: *mut Win32FileAttributeData,
        ) -> i32;

        fn FindFirstFileExW(
            file_name: *const u16,
            info_level: i32,
            find_data: *mut Win32FindDataW,
            search_op: i32,
            search_filter: *const c_void,
            additional_flags: u32,
        ) -> isize;

        fn FindNextFileW(handle: isize, find_data: *mut Win32FindDataW) -> i32;
        fn FindClose(handle: isize) -> i32;
        fn GetLastError() -> u32;
    }

    #[inline]
    fn filetime_to_unix_nanos(ft: FileTime) -> i64 {
        let ticks = (u64::from(ft.high) << 32) | u64::from(ft.low);
        let delta = i128::from(ticks) - WINDOWS_UNIX_EPOCH_100NS;
        i64::try_from(delta.saturating_mul(100)).unwrap_or(0)
    }

    #[inline]
    fn file_size(high: u32, low: u32) -> u64 {
        (u64::from(high) << 32) | u64::from(low)
    }

    /// Fast `GetFileAttributesExW` stat returning `None` when the path is a reparse point
    /// (so caller follows symlinks via `fs::metadata`) or exceeds the stack buffer.
    pub(super) fn try_stat_fast(path: &Path) -> Option<FileState> {
        let mut buf = [0u16; STACK_UTF16_LIMIT + 1];
        let mut len = 0usize;
        for unit in path.as_os_str().encode_wide() {
            if len >= STACK_UTF16_LIMIT {
                return None;
            }
            buf[len] = if unit == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                unit
            };
            len += 1;
        }
        if len == 0 {
            return None;
        }
        buf[len] = 0;

        let mut data = Win32FileAttributeData::default();
        // SAFETY: `buf` is nul-terminated UTF-16 and `data` is a valid out-pointer.
        let ok =
            unsafe { GetFileAttributesExW(buf.as_ptr(), GET_FILE_EX_INFO_STANDARD, &raw mut data) };
        if ok != 0 {
            if data.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
            return Some(FileState {
                exists: true,
                mtime_nanos: filetime_to_unix_nanos(data.last_write_time),
                size: file_size(data.file_size_high, data.file_size_low),
                digest: None,
            });
        }
        // SAFETY: `GetLastError` reads thread-local Win32 error state.
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Some(FileState::default());
        }
        None
    }

    fn resolve_full_path(base_dir: &Path, rel: &str) -> PathBuf {
        let p = Path::new(rel);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    }

    fn stat_single(base_dir: &Path, rel: &str) -> FileState {
        let full = resolve_full_path(base_dir, rel);
        try_stat_fast(&full).unwrap_or_else(|| stat_path_std(&full).unwrap_or_default())
    }

    #[derive(Clone, Copy)]
    struct DirEntry {
        state: FileState,
        is_reparse: bool,
    }

    fn scan_directory(dir_path: &Path) -> Option<HashMap<String, DirEntry>> {
        let mut wide: Vec<u16> = dir_path
            .as_os_str()
            .encode_wide()
            .map(|u| {
                if u == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    u
                }
            })
            .collect();
        if wide.is_empty() || wide.len() >= STACK_UTF16_LIMIT {
            return None;
        }
        if *wide.last().unwrap_or(&0) != u16::from(b'\\') {
            wide.push(u16::from(b'\\'));
        }
        wide.push(u16::from(b'*'));
        wide.push(0);

        let mut ffd = std::mem::MaybeUninit::<Win32FindDataW>::uninit();
        // SAFETY: `wide` is nul-terminated UTF-16 and `ffd` is valid writable storage.
        let handle = unsafe {
            FindFirstFileExW(
                wide.as_ptr(),
                FIND_EX_INFO_BASIC,
                ffd.as_mut_ptr(),
                FIND_EX_SEARCH_NAME_MATCH,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: `GetLastError` reads thread-local Win32 error state.
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND || err == ERROR_DIRECTORY
            {
                return Some(HashMap::new());
            }
            return None;
        }

        let mut entries = HashMap::new();
        loop {
            // SAFETY: `FindFirstFileExW`/`FindNextFileW` initialized `ffd` on success.
            let data = unsafe { ffd.assume_init_ref() };
            let name_len = data
                .file_name
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.file_name.len());
            if name_len > 0 {
                let slice = &data.file_name[..name_len];
                let is_dot =
                    slice == [u16::from(b'.')] || slice == [u16::from(b'.'), u16::from(b'.')];
                if !is_dot {
                    let name = char::decode_utf16(slice.iter().copied())
                        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                        .flat_map(char::to_lowercase)
                        .collect::<String>();
                    let is_reparse = data.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
                    let state = FileState {
                        exists: true,
                        mtime_nanos: filetime_to_unix_nanos(data.last_write_time),
                        size: file_size(data.file_size_high, data.file_size_low),
                        digest: None,
                    };
                    entries.insert(name, DirEntry { state, is_reparse });
                }
            }
            // SAFETY: `handle` is a valid search handle and `ffd` is valid writable storage.
            if unsafe { FindNextFileW(handle, ffd.as_mut_ptr()) } == 0 {
                break;
            }
        }
        // SAFETY: `handle` was returned by `FindFirstFileExW` and is closed once.
        unsafe {
            FindClose(handle);
        }
        Some(entries)
    }

    type DirStatItem<'a> = (usize, &'a str, &'a str);

    pub(super) fn stat_batch_by_dir(base_dir: &Path, paths: &[&str]) -> Vec<FileState> {
        let mut by_dir: HashMap<&str, Vec<DirStatItem<'_>>> = HashMap::new();
        for (idx, &rel) in paths.iter().enumerate() {
            let (dir_key, file_name) = match rel.rfind(['/', '\\']) {
                Some(pos) => (&rel[..pos], &rel[pos + 1..]),
                None => ("", rel),
            };
            by_dir
                .entry(dir_key)
                .or_default()
                .push((idx, rel, file_name));
        }

        let groups: Vec<(&str, Vec<DirStatItem<'_>>)> = by_dir.into_iter().collect();
        let batch_results: Vec<Vec<(usize, FileState)>> = groups
            .into_par_iter()
            .map(|(dir_key, items)| {
                let can_scan_dir = items.len() >= 2
                    && !dir_key.contains("..")
                    && items
                        .iter()
                        .all(|&(_, _, name)| !name.is_empty() && name != "." && name != "..");
                if can_scan_dir {
                    let dir_path = if dir_key.is_empty() {
                        base_dir.to_path_buf()
                    } else if Path::new(dir_key).is_absolute() {
                        PathBuf::from(dir_key)
                    } else {
                        base_dir.join(dir_key)
                    };
                    if let Some(entries) = scan_directory(&dir_path) {
                        return items
                            .into_iter()
                            .map(|(idx, rel, file_name)| {
                                let key: String =
                                    file_name.chars().flat_map(char::to_lowercase).collect();
                                let st = match entries.get(&key) {
                                    Some(entry) if !entry.is_reparse => entry.state,
                                    Some(_) => {
                                        let full = resolve_full_path(base_dir, rel);
                                        stat_path_std(&full).unwrap_or_default()
                                    }
                                    None => FileState::default(),
                                };
                                (idx, st)
                            })
                            .collect();
                    }
                }
                items
                    .into_iter()
                    .map(|(idx, rel, _)| (idx, stat_single(base_dir, rel)))
                    .collect()
            })
            .collect();

        let mut out = vec![FileState::default(); paths.len()];
        for chunk in batch_results {
            for (idx, st) in chunk {
                out[idx] = st;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_and_digest_existing_and_missing_files() {
        let dir = std::env::temp_dir().join(format!("jonin-fs-stat-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("hello.txt");
        fs::write(&file, b"hello jonin").expect("write file");

        let st = stat_path(&file).expect("stat existing");
        assert!(st.exists);
        assert_eq!(st.size, 11);
        assert_ne!(st.mtime_nanos, 0);
        assert_eq!(
            st,
            stat_path_std(&file).expect("std stat matches fast stat")
        );

        let dig = digest_path(&file).expect("digest existing");
        assert_eq!(dig, Some(Digest(*blake3::hash(b"hello jonin").as_bytes())));

        let missing = dir.join("nope.txt");
        let mst = stat_path(&missing).expect("stat missing");
        assert!(!mst.exists);
        assert_eq!(digest_path(&missing).expect("digest missing"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_batch_matches_std_stat_across_directories() {
        let dir = std::env::temp_dir().join(format!("jonin-fs-batch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).expect("mkdir sub");

        let mut rels = Vec::new();
        for i in 0..40 {
            let name = format!("sub/file_{i:02}.txt");
            fs::write(dir.join(&name), format!("payload-{i}")).expect("write");
            rels.push(name);
        }
        rels.push(String::from("sub/missing.txt"));
        rels.push(String::from("no_such_dir/a.txt"));
        rels.push(String::from("no_such_dir/b.txt"));

        let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
        let batched = stat_batch(&dir, &refs);
        assert_eq!(batched.len(), refs.len());
        for (rel, got) in refs.iter().zip(batched) {
            let expected = stat_path_std(&dir.join(rel)).expect("std stat");
            assert_eq!(got, expected, "mismatch for {rel}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
