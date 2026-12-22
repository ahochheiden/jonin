use std::path::{Path, PathBuf};

use jonin_graph::{canonicalize_path, PathStyle};
#[cfg(feature = "watchman")]
use watchman_rs_client::{Client, NameQuery, Root, Since};

#[cfg(feature = "watchman")]
pub type WatchmanError = watchman_rs_client::Error;
#[cfg(not(feature = "watchman"))]
pub type WatchmanError = std::io::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WatchmanMode {
    #[default]
    Auto,
    Force,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchmanDelta {
    pub root: String,
    pub clock: String,
    pub is_fresh_instance: bool,
    pub changed_paths: Vec<String>,
}

/// Normalize a directory root path to canonical forward slashes with uppercase Windows drive.
pub fn normalize_root_path(path: &Path, style: PathStyle) -> String {
    let raw = path.to_string_lossy();
    let mut canon = canonicalize_path(&raw, style).into_owned();
    if style == PathStyle::Windows && canon.len() >= 2 && canon.as_bytes()[1] == b':' {
        canon[..1].make_ascii_uppercase();
    }
    if canon.len() > 1 && canon.ends_with('/') && !(canon.len() == 3 && canon.as_bytes()[1] == b':')
    {
        canon.pop();
    }
    canon
}

/// Query Watchman for paths changed under `build_dir` since `prev_clock`.
/// Returns `Ok(None)` when Watchman is disabled or unavailable in `Auto` mode.
pub fn query_watchman(
    build_dir: &Path,
    prev_root: Option<&str>,
    prev_clock: Option<&str>,
    path_style: PathStyle,
    mode: WatchmanMode,
) -> Result<Option<WatchmanDelta>, WatchmanError> {
    let saved = match (prev_root, prev_clock) {
        (Some(r), Some(c)) => vec![(r.to_owned(), c.to_owned())],
        _ => Vec::new(),
    };
    let deltas = query_watchman_roots(build_dir, &[], &saved, path_style, mode)?;
    Ok(deltas.into_iter().next())
}

/// Query Watchman across `build_dir` and any extra source directories (e.g. `topsrcdir`),
/// deduplicating shared roots and returning changed paths as canonical absolute paths.
pub fn query_watchman_roots(
    build_dir: &Path,
    extra_dirs: &[PathBuf],
    saved_clocks: &[(String, String)],
    path_style: PathStyle,
    mode: WatchmanMode,
) -> Result<Vec<WatchmanDelta>, WatchmanError> {
    if mode == WatchmanMode::Off {
        return Ok(Vec::new());
    }
    query_roots(build_dir, extra_dirs, saved_clocks, path_style, mode)
}

#[cfg(not(feature = "watchman"))]
fn query_roots(
    _build_dir: &Path,
    _extra_dirs: &[PathBuf],
    _saved_clocks: &[(String, String)],
    _path_style: PathStyle,
    mode: WatchmanMode,
) -> Result<Vec<WatchmanDelta>, WatchmanError> {
    if mode == WatchmanMode::Force {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "jonin was built without the `watchman` feature",
        ));
    }
    Ok(Vec::new())
}

#[cfg(feature = "watchman")]
fn query_roots(
    build_dir: &Path,
    extra_dirs: &[PathBuf],
    saved_clocks: &[(String, String)],
    path_style: PathStyle,
    mode: WatchmanMode,
) -> Result<Vec<WatchmanDelta>, WatchmanError> {
    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(err) => {
            return if mode == WatchmanMode::Force {
                Err(err)
            } else {
                Ok(Vec::new())
            };
        }
    };

    let mut unique_roots: Vec<(String, PathBuf)> = Vec::new();
    for dir in std::iter::once(build_dir).chain(extra_dirs.iter().map(PathBuf::as_path)) {
        if !dir.is_dir() {
            continue;
        }
        let root = match client.watch_project(dir) {
            Ok(r) => r,
            Err(err) => {
                if mode == WatchmanMode::Force && dir == build_dir {
                    return Err(err);
                }
                continue;
            }
        };
        let root_key = normalize_root_path(&root.watch, path_style);
        if !unique_roots
            .iter()
            .any(|(k, _)| paths_equal(k, &root_key, path_style))
        {
            unique_roots.push((root_key, root.watch));
        }
    }

    let mut deltas = Vec::with_capacity(unique_roots.len());
    for (root_key, watch_path) in unique_roots {
        let prev_clock = saved_clocks
            .iter()
            .find(|(r, _)| paths_equal(r, &root_key, path_style))
            .map(|(_, c)| c.as_str());
        let since = prev_clock.map(Since::Clock);
        let query = NameQuery {
            since,
            expression: None::<()>,
            empty_on_fresh_instance: true,
        };
        let root = Root {
            watch: watch_path,
            relative_path: None,
        };
        let names = match client.query_names(&root, &query) {
            Ok(n) => n,
            Err(err) => {
                if mode == WatchmanMode::Force && deltas.is_empty() {
                    return Err(err);
                }
                continue;
            }
        };
        let clock = names.clock.to_owned();
        let is_fresh_instance = names.is_fresh_instance || since.is_none();

        let mut changed_paths = Vec::new();
        if !is_fresh_instance {
            changed_paths.reserve(names.len());
            for p in names.paths() {
                if let Some(s) = p.to_str() {
                    let rel = canonicalize_path(s, path_style);
                    let abs = join_root_rel(&root_key, &rel);
                    changed_paths.push(abs);
                }
            }
        }

        deltas.push(WatchmanDelta {
            root: root_key,
            clock,
            is_fresh_instance,
            changed_paths,
        });
    }

    Ok(deltas)
}

pub(crate) fn paths_equal(a: &str, b: &str, style: PathStyle) -> bool {
    if style == PathStyle::Windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

pub(crate) fn join_root_rel(root: &str, rel: &str) -> String {
    if rel.is_empty() || rel == "." {
        return root.to_owned();
    }
    let mut out = String::with_capacity(root.len() + 1 + rel.len());
    out.push_str(root);
    if !root.ends_with('/') {
        out.push('/');
    }
    out.push_str(rel);
    out
}
