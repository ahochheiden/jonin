mod cli;

use std::env;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use jonin_core::{
    compute_plan, manifests_fresh, parse_file, read_snapshot, stat_path, to_cached, write_snapshot,
    BuildDb, EdgeId, Graph, HashFs, LogLoadStatus, NinjaDepsLog, NinjaLog, NodeId, WatchmanMode,
    COMPAT_NINJA_VERSION,
};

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

    let db_path = base_dir.join(".jonin_db");
    let mut db = load_or_migrate_db(&base_dir, &db_path);

    let load_start = Instant::now();
    let (graph, loaded_from_snapshot) =
        match load_graph(&base_dir, &cli.file, cli.snapshot.as_deref(), &mut db) {
            Ok(res) => res,
            Err(msg) => {
                eprintln!("jonin: error: {msg}");
                return ExitCode::FAILURE;
            }
        };
    let load_elapsed = load_start.elapsed();

    if let Some((tool, args)) = parsed.tool {
        if !loaded_from_snapshot && cli.snapshot.is_some() {
            let _ = db.write_file(&db_path);
        }
        if show_stats {
            print_load_stats(
                load_elapsed.as_secs_f64() * 1000.0,
                loaded_from_snapshot,
                &graph,
            );
        }
        return run_tool(&graph, &tool, &args);
    }

    let sync_start = Instant::now();
    let mut hfs = HashFs::new(base_dir.clone(), graph.node_count(), cli.digest);
    let sync_report = match hfs.sync(&graph, &db, watchman_mode) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("jonin: error: watchman sync failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    let sync_elapsed = sync_start.elapsed();

    let plan_start = Instant::now();
    let plan = match compute_plan(&graph, &hfs, &db, &cli.targets, explain) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("jonin: error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let plan_elapsed = plan_start.elapsed();

    hfs.export_to_db(&graph, &mut db, &sync_report);
    let _ = db.write_file(&db_path);

    if explain {
        for item in &plan.explanations {
            eprintln!("jonin explain: {}", item.reason);
        }
    }

    if show_stats {
        print_load_stats(
            load_elapsed.as_secs_f64() * 1000.0,
            loaded_from_snapshot,
            &graph,
        );
        eprintln!(
            "jonin: sync {:.3}ms (watchman_delta={}, stats={}, changed={}), plan {:.3}ms ({} wanted, {} dirty)",
            sync_elapsed.as_secs_f64() * 1000.0,
            sync_report.used_watchman_delta,
            sync_report.stat_count,
            sync_report.watchman_changed_count,
            plan_elapsed.as_secs_f64() * 1000.0,
            plan.wanted_edges.len(),
            plan.dirty_edges.len(),
        );
    }

    if plan.dirty_edges.is_empty() {
        if !cli.quiet {
            println!("ninja: no work to do.");
        }
        return ExitCode::SUCCESS;
    }

    if cli.dry_run {
        let mut cmd = String::new();
        let total = plan.dirty_edges.len();
        for (i, &edge) in plan.dirty_edges.iter().enumerate() {
            if !cli.quiet {
                if cli.verbose {
                    graph.expand_edge_var(edge, "command", &mut cmd);
                    println!("[{}/{total}] {cmd}", i + 1);
                } else {
                    if !graph.expand_edge_var(edge, "description", &mut cmd) || cmd.is_empty() {
                        graph.expand_edge_var(edge, "command", &mut cmd);
                    }
                    println!("[{}/{total}] {cmd}", i + 1);
                }
            }
        }
        return ExitCode::SUCCESS;
    }

    eprintln!(
        "jonin: {} dirty edge(s) ready (execution lands in Phase 3; pass -n for dry run)",
        plan.dirty_edges.len()
    );
    ExitCode::FAILURE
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
        .map_or_default(|(l, _)| l);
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

fn load_graph(
    base_dir: &Path,
    manifest: &Path,
    snapshot: Option<&Path>,
    db: &mut BuildDb,
) -> Result<(Graph, bool), String> {
    if let Some(snap_path) = snapshot {
        if snap_path.exists() {
            if let Ok(Ok(graph)) = read_snapshot(snap_path) {
                if manifests_fresh(base_dir, &graph.manifest_files, db) {
                    return Ok((graph, true));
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

fn print_tool_list() {
    println!("jonin subtools:");
    println!("    list      list available subtools");
    println!("    rules     list all rules");
    println!("    targets   list targets by their rule or depth in the DAG");
}

fn run_tool(graph: &Graph, tool: &str, args: &[String]) -> ExitCode {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let res = match tool {
        "rules" => tool_rules(graph, args, &mut out),
        "targets" => tool_targets(graph, args, &mut out),
        other => {
            eprintln!("jonin: error: unknown tool '{other}'");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = res.and_then(|()| out.flush()) {
        eprintln!("jonin: error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn tool_rules(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let show_desc = args.iter().any(|a| a == "-d");
    let desc_var = graph.bindings.vars.get("description");
    let mut scratch = String::new();
    for rule in &graph.rules {
        if show_desc {
            let desc = desc_var
                .and_then(|var| graph.bindings.lookup_range(rule.bindings, var))
                .map(|span| {
                    graph
                        .bindings
                        .expand_in_scope(span, jonin_core::ScopeId::ROOT, &mut scratch);
                    scratch.as_str()
                });
            if let Some(text) = desc {
                writeln!(out, "{}: {text}", rule.name)?;
                continue;
            }
        }
        writeln!(out, "{}", rule.name)?;
    }
    Ok(())
}

fn tool_targets(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let mode = args.first().map_or("depth", String::as_str);
    match mode {
        "all" => {
            for e in 0..graph.edge_count() {
                let eid = EdgeId(e as u32);
                let rule_name = &graph.rules[graph.edge_rule[e].0 as usize].name;
                for &node in graph.edge_all_outputs(eid) {
                    writeln!(out, "{}: {rule_name}", graph.node_path(node))?;
                }
            }
        }
        "rule" => {
            let wanted_rule = args.get(1).map(String::as_str);
            for e in 0..graph.edge_count() {
                let eid = EdgeId(e as u32);
                let rule_name = &graph.rules[graph.edge_rule[e].0 as usize].name;
                if wanted_rule.is_none_or(|w| w == rule_name) {
                    for &node in graph.edge_all_outputs(eid) {
                        writeln!(out, "{}", graph.node_path(node))?;
                    }
                }
            }
        }
        "depth" => {
            let max_depth = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            for n in 0..graph.node_count() {
                let nid = NodeId(n as u32);
                if graph.node_out_edges(nid).is_empty() && graph.node_in_edge(nid).is_some() {
                    print_target_depth(graph, nid, 0, max_depth, out)?;
                }
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown targets mode '{other}'"),
            ));
        }
    }
    Ok(())
}

fn print_target_depth(
    graph: &Graph,
    node: NodeId,
    indent: usize,
    remaining_depth: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    for _ in 0..indent {
        out.write_all(b"  ")?;
    }
    if let Some(edge) = graph.node_in_edge(node) {
        let rule_name = &graph.rules[graph.edge_rule[edge.0 as usize].0 as usize].name;
        writeln!(out, "{}: {rule_name}", graph.node_path(node))?;
        if remaining_depth > 1 {
            for &input in graph.edge_all_inputs(edge) {
                print_target_depth(graph, input, indent + 1, remaining_depth - 1, out)?;
            }
        }
    } else {
        writeln!(out, "{}", graph.node_path(node))?;
    }
    Ok(())
}
