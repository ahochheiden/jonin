mod cli;
mod tools;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use jonin_core::{
    check_manifest_needs_rebuild, manifests_fresh, parse_file, read_snapshot, resolve_state_dir,
    run_build, stat_path, to_cached, write_snapshot, BuildDb, EdgeWeighting, EventFormat, Graph,
    LogLoadStatus, NinjaDepsLog, NinjaLog, RunOptions, WatchmanMode, COMPAT_NINJA_VERSION,
    DEFAULT_CHECKPOINT_INTERVAL,
};
use tools::{print_tool_list, run_tool, ToolContext};

#[cfg(not(target_os = "linux"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let parsed = match cli::parse_args(env::args()) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = err.print();
            return if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };

    let cli = parsed.cli;
    if cli.version {
        println!(
            "{COMPAT_NINJA_VERSION} (jonin {})",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }

    if let Some((ref tool, _)) = parsed.tool {
        if tool == "list" {
            print_tool_list();
            return ExitCode::SUCCESS;
        }
    }

    if cli.debug.iter().any(|m| m == "list") {
        print_debug_list();
        return ExitCode::SUCCESS;
    }

    if cli.warn.iter().any(|w| w == "list") {
        print_warn_list();
        return ExitCode::SUCCESS;
    }

    let watchman_mode = match cli.watchman.as_str() {
        "auto" => WatchmanMode::Auto,
        "force" => WatchmanMode::Force,
        "off" => WatchmanMode::Off,
        other => {
            eprintln!(
                "jonin: error: invalid --watchman mode '{other}' (expected auto, force, or off)"
            );
            return ExitCode::FAILURE;
        }
    };

    let event_format = match cli.events.as_str() {
        "none" => EventFormat::None,
        "json" => EventFormat::Json,
        other => {
            eprintln!("jonin: error: invalid --events format '{other}' (expected none or json)");
            return ExitCode::FAILURE;
        }
    };

    let edge_weighting = match cli.critical_path.as_str() {
        "tiers" => EdgeWeighting::Tiers,
        "duration" => EdgeWeighting::Duration,
        other => {
            eprintln!(
                "jonin: error: invalid --critical-path mode '{other}' (expected tiers or duration)"
            );
            return ExitCode::FAILURE;
        }
    };

    if let Some(dir) = &cli.chdir {
        if let Err(err) = env::set_current_dir(dir) {
            eprintln!("jonin: fatal: chdir to '{}' - {err}", dir.display());
            return ExitCode::FAILURE;
        }
    }

    let base_dir = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("jonin: fatal: current_dir failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let show_stats = cli.debug.iter().any(|m| m == "stats");
    let explain = cli.debug.iter().any(|m| m == "explain");
    let keep_depfile = cli.debug.iter().any(|m| m == "keepdepfile");
    let keep_rsp = cli.debug.iter().any(|m| m == "keeprsp");

    let skip_initial_db = cli.snapshot.is_none()
        && parsed
            .tool
            .as_ref()
            .is_some_and(|(name, _)| is_manifest_only_tool(name));

    let db_load_start = Instant::now();
    let mut db_path = base_dir.join(".jonin_db");
    let mut db = if skip_initial_db {
        BuildDb::new()
    } else {
        load_or_migrate_db(&base_dir, &db_path)
    };
    let mut db_load_elapsed = db_load_start.elapsed();

    let load_start = Instant::now();
    let (mut graph, mut loaded_from_snapshot) =
        match load_graph(&base_dir, &cli.file, cli.snapshot.as_deref(), &mut db, true) {
            Ok(res) => res,
            Err(msg) => {
                eprintln!("jonin: error: {msg}");
                return ExitCode::FAILURE;
            }
        };
    let load_elapsed = load_start.elapsed();

    let state_dir = resolve_state_dir(&base_dir, &graph);
    if state_dir != base_dir {
        db_path = state_dir.join(".jonin_db");
        if !skip_initial_db {
            let reload_start = Instant::now();
            db = load_or_migrate_db(&state_dir, &db_path);
            db_load_elapsed += reload_start.elapsed();
        }
    }

    if let Some((tool, args)) = parsed.tool {
        if !loaded_from_snapshot && cli.snapshot.is_some() {
            write_db(&db, &state_dir, &db_path);
        }
        if show_stats {
            print_load_stats(
                load_elapsed.as_secs_f64() * 1000.0,
                loaded_from_snapshot,
                &graph,
            );
        }
        let ctx = ToolContext {
            base_dir: &base_dir,
            db_path: &db_path,
            dry_run: cli.dry_run,
            verbose: cli.verbose,
            seed_edge_weights: cli.seed_edge_weights.as_deref(),
            watchman_mode,
        };
        return run_tool(&mut graph, &mut db, &ctx, &tool, &args);
    }

    jonin_core::interrupt::install();

    // If the manifest itself is generated by a rule in the graph, rebuild and reload it first.
    const MAX_MANIFEST_REBUILDS: usize = 100;
    if !cli.dry_run {
        for attempt in 0..=MAX_MANIFEST_REBUILDS {
            let Some(manifest_target) = check_manifest_needs_rebuild(&graph, &base_dir, &cli.file)
            else {
                break;
            };
            let gen_opts = RunOptions {
                base_dir: base_dir.clone(),
                manifest: cli.file.clone(),
                targets: vec![manifest_target],
                jobs: cli.jobs,
                keep_going: cli.keep_going,
                dry_run: false,
                verbose: cli.verbose,
                quiet: cli.quiet,
                print_no_work: false,
                explain,
                keep_depfile,
                keep_rsp,
                jobserver_pool: cli.jobserver_pool,
                seed_edge_weights: cli.seed_edge_weights.clone(),
                edge_weighting,
                checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
                watchman: watchman_mode,
                use_digests: cli.digest,
                event_format,
            };
            match run_build(&mut graph, &mut db, &gen_opts) {
                Ok(gen_summary) if gen_summary.failures > 0 => return ExitCode::FAILURE,
                Ok(gen_summary) if gen_summary.edges_run > 0 => {
                    if attempt == MAX_MANIFEST_REBUILDS {
                        eprintln!(
                            "jonin: error: manifest '{}' still dirty after {MAX_MANIFEST_REBUILDS} tries, perhaps system time is not set",
                            cli.file.display()
                        );
                        return ExitCode::FAILURE;
                    }
                    let reloaded = match load_graph(
                        &base_dir,
                        &cli.file,
                        cli.snapshot.as_deref(),
                        &mut db,
                        false,
                    ) {
                        Ok((g, _)) => g,
                        Err(msg) => {
                            eprintln!("jonin: error: {msg}");
                            return ExitCode::FAILURE;
                        }
                    };
                    graph = reloaded;
                    loaded_from_snapshot = false;
                }
                Ok(_) => break,
                Err(err) => {
                    eprintln!("jonin: error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    let opts = RunOptions {
        base_dir: base_dir.clone(),
        manifest: cli.file.clone(),
        targets: cli.targets,
        jobs: cli.jobs,
        keep_going: cli.keep_going,
        dry_run: cli.dry_run,
        verbose: cli.verbose,
        quiet: cli.quiet,
        print_no_work: true,
        explain,
        keep_depfile,
        keep_rsp,
        jobserver_pool: cli.jobserver_pool,
        seed_edge_weights: cli.seed_edge_weights,
        edge_weighting,
        checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
        watchman: watchman_mode,
        use_digests: cli.digest,
        event_format,
    };

    let summary = match run_build(&mut graph, &mut db, &opts) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("jonin: error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let db_write_start = Instant::now();
    let mut wrote_db = false;
    if summary.db_dirty || (!loaded_from_snapshot && cli.snapshot.is_some()) {
        write_db(&db, &state_dir, &db_path);
        wrote_db = true;
    }
    let db_write_elapsed = db_write_start.elapsed();

    if show_stats {
        print_load_stats(
            load_elapsed.as_secs_f64() * 1000.0,
            loaded_from_snapshot,
            &graph,
        );
        eprintln!(
            "jonin: db_load {:.3}ms, sync {:.3}ms (watchman_delta={}, stats={}, changed={}), plan {:.3}ms ({} wanted, {} dirty), build {:.3}ms ({} run, {} failed), db_write {:.3}ms (wrote={})",
            db_load_elapsed.as_secs_f64() * 1000.0,
            summary.sync_elapsed.as_secs_f64() * 1000.0,
            summary.sync_report.used_watchman_delta,
            summary.sync_report.stat_count,
            summary.sync_report.watchman_changed_count,
            summary.plan_elapsed.as_secs_f64() * 1000.0,
            summary.plan.wanted_edges.len(),
            summary.plan.dirty_edges.len(),
            summary.build_elapsed.as_secs_f64() * 1000.0,
            summary.edges_run,
            summary.failures,
            db_write_elapsed.as_secs_f64() * 1000.0,
            wrote_db,
        );
    }

    if summary.exit_code != 0 {
        std::process::exit(summary.exit_code);
    }
    ExitCode::SUCCESS
}

fn write_db(db: &BuildDb, state_dir: &Path, db_path: &Path) {
    if let Err(err) = std::fs::create_dir_all(state_dir).and_then(|()| db.write_file(db_path)) {
        eprintln!("jonin: warning: writing {}: {err}", db_path.display());
    }
}

fn load_or_migrate_db(base_dir: &Path, db_path: &Path) -> BuildDb {
    match BuildDb::load_file(db_path) {
        Ok(Some(Ok(db))) => return db,
        Ok(Some(Err(err))) => eprintln!("jonin: warning: ignoring {}: {err}", db_path.display()),
        Err(err) => eprintln!("jonin: warning: reading {}: {err}", db_path.display()),
        Ok(None) => {}
    }
    let mut db = BuildDb::new();
    let ninja_log_path = base_dir.join(".ninja_log");
    let ninja_deps_path = base_dir.join(".ninja_deps");
    let log = NinjaLog::load(&ninja_log_path, false)
        .ok()
        .filter(|(_, status)| *status == LogLoadStatus::Loaded)
        .map(|(l, _)| l)
        .unwrap_or_default();
    let deps = NinjaDepsLog::load_file(&ninja_deps_path)
        .ok()
        .flatten()
        .and_then(Result::ok);
    if !log.entries.is_empty() || deps.is_some() {
        db.import_ninja_logs(&log, deps.as_ref());
    }
    db
}

fn print_load_stats(ms: f64, from_snapshot: bool, graph: &Graph) {
    let source = if from_snapshot {
        "snapshot"
    } else {
        "manifest"
    };
    eprintln!(
        "jonin: loaded {source} in {ms:.3}ms ({} nodes, {} edges, {} rules, {} pools)",
        graph.node_count(),
        graph.edge_count(),
        graph.rule_count(),
        graph.pool_count(),
    );
}

fn print_debug_list() {
    println!("debugging modes:");
    println!("  stats        print operation counts/timing info");
    println!("  explain      explain what caused a command to execute");
    println!("  keepdepfile  don't delete depfiles after they're read by jonin");
    println!("  keeprsp      don't delete @response files on success");
    println!("multiple modes can be enabled via -d FOO -d BAR");
}

fn print_warn_list() {
    println!("warning flags:");
    println!("  dupbuild={{err,warn}}    multiple build lines for one output");
    println!("  phonycycle={{err,warn}}  phony build statement references itself");
}

fn is_manifest_only_tool(name: &str) -> bool {
    matches!(
        name,
        "commands" | "compdb" | "compdb-targets" | "graph" | "query" | "rules" | "targets"
    )
}

fn load_graph(
    base_dir: &Path,
    manifest: &Path,
    snapshot: Option<&Path>,
    db: &mut BuildDb,
    allow_snapshot: bool,
) -> Result<(Graph, bool), String> {
    if allow_snapshot {
        if let Some(snap_path) = snapshot {
            if snap_path.exists() {
                if let Ok(Ok(graph)) = read_snapshot(snap_path) {
                    if manifests_fresh(base_dir, &graph.manifest_files, db) {
                        return Ok((graph, true));
                    }
                }
            }
        }
    }

    let manifest_str = manifest
        .to_str()
        .ok_or_else(|| format!("non UTF-8 manifest path '{}'", manifest.display()))?;
    let graph = parse_file(manifest_str).map_err(|err| err.to_string())?;

    for mf in &graph.manifest_files {
        let full = if Path::new(mf).is_absolute() {
            PathBuf::from(mf)
        } else {
            base_dir.join(mf)
        };
        if let Ok(st) = stat_path(&full) {
            db.set_file_state(mf, to_cached(st));
        }
    }

    if let Some(snap_path) = snapshot {
        write_snapshot(&graph, snap_path)
            .map_err(|err| format!("writing snapshot '{}': {err}", snap_path.display()))?;
    }

    Ok((graph, false))
}
