use std::path::Path;

use jonin_graph::{canonicalize_path, PathStyle};
use watchman_rs_client::{Client, NameQuery, Since};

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

/// Query Watchman for paths changed under `build_dir` since `prev_clock`.
/// Returns `Ok(None)` when Watchman is disabled or unavailable in `Auto` mode.
pub fn query_watchman(
    build_dir: &Path,
    prev_root: Option<&str>,
    prev_clock: Option<&str>,
    path_style: PathStyle,
    mode: WatchmanMode,
) -> Result<Option<WatchmanDelta>, watchman_rs_client::Error> {
    if mode == WatchmanMode::Off {
        return Ok(None);
    }

    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(err) => {
            return if mode == WatchmanMode::Force {
                Err(err)
            } else {
                Ok(None)
            };
        }
    };

    let root = match client.watch_project(build_dir) {
        Ok(r) => r,
        Err(err) => {
            return if mode == WatchmanMode::Force {
                Err(err)
            } else {
                Ok(None)
            };
        }
    };

    let root_key = root.watch.to_string_lossy().into_owned();
    let since = if prev_root == Some(root_key.as_str()) {
        prev_clock.map(Since::Clock)
    } else {
        None
    };

    let query = NameQuery {
        since,
        expression: None::<()>,
        empty_on_fresh_instance: true,
    };
    let names = match client.query_names(&root, &query) {
        Ok(n) => n,
        Err(err) => {
            return if mode == WatchmanMode::Force {
                Err(err)
            } else {
                Ok(None)
            };
        }
    };
    let clock = names.clock.to_owned();
    let is_fresh_instance = names.is_fresh_instance || since.is_none();

    let mut changed_paths = Vec::new();
    if !is_fresh_instance {
        changed_paths.reserve(names.len());
        for p in names.paths() {
            if let Some(s) = p.to_str() {
                changed_paths.push(canonicalize_path(s, path_style).into_owned());
            }
        }
    }

    Ok(Some(WatchmanDelta {
        root: root_key,
        clock,
        is_fresh_instance,
        changed_paths,
    }))
}
