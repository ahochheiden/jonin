use std::collections::HashMap;
use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use jonin_exec::{ActionSpec, DepMode, Executor, LocalExecutor, EXIT_INTERRUPTED};
use jonin_fs::{
    stat_path, to_cached, ExtraStates, FsView, HashFs, SyncReport, SyncScope, WatchmanMode,
};
use jonin_graph::{canonicalize_path, edge_flags, EdgeId, Graph, PoolId};
use jonin_parse::parse_dyndep_file;
use jonin_sched::{
    bucket_for_edge, compute_critical_path_weights, connect_from_auth,
    create_local_client_from_pool, parse_makeflags, Bucket, EdgeWeighting, JobSlot, JobserverAuth,
    JobserverClient, JobserverPool, MemoryMonitor, ReadyScheduler,
};
use jonin_state::{
    compute_build_hash, file_fingerprint, ninja_command_hash, unix_nanos_to_ninja_mtime, BuildDb,
    BuildRecord, CachedFileState, DbPathId, DepsLogAppender, LogLoadStatus, NinjaLog,
    NinjaLogEntry,
};

use crate::events::{EventEmitter, EventFormat, FinishEvent, StartEvent};
use crate::interrupt::interrupted;
use crate::plan::{
    collect_sync_scope, collect_wanted_subgraph, compute_plan_for_edges, digested_outputs,
    expand_hash_command, is_edge_self_clean, node_record, phony_alias_inputs, BuildPlan, PlanError,
};
use crate::status::{ActiveTaskDisplay, ProgressSnapshot, StatusPrinter};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub base_dir: PathBuf,
    pub manifest: PathBuf,
    pub targets: Vec<String>,
    pub jobs: Option<usize>,
    pub keep_going: usize,
    pub dry_run: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub print_no_work: bool,
    pub explain: bool,
    pub keep_depfile: bool,
    pub keep_rsp: bool,
    pub jobserver_pool: bool,
    pub seed_edge_weights: Option<PathBuf>,
    pub edge_weighting: EdgeWeighting,
    pub checkpoint_interval: Duration,
    pub watchman: WatchmanMode,
    pub use_digests: bool,
    pub event_format: EventFormat,
}

struct InFlight {
    slot: Option<JobSlot>,
    started: Instant,
    label: String,
}

pub const DEFAULT_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(30);

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            base_dir: PathBuf::from("."),
            manifest: PathBuf::from("build.ninja"),
            targets: Vec::new(),
            jobs: None,
            keep_going: 1,
            dry_run: false,
            verbose: false,
            quiet: false,
            print_no_work: true,
            explain: false,
            keep_depfile: false,
            keep_rsp: false,
            jobserver_pool: false,
            seed_edge_weights: None,
            edge_weighting: EdgeWeighting::Tiers,
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            watchman: WatchmanMode::Auto,
            use_digests: false,
            event_format: EventFormat::None,
        }
    }
}

#[derive(Debug)]
pub struct BuildSummary {
    pub plan: BuildPlan,
    pub sync_report: SyncReport,
    pub edges_run: usize,
    pub failures: usize,
    pub exit_code: i32,
    pub db_dirty: bool,
    pub sync_elapsed: Duration,
    pub plan_elapsed: Duration,
    pub build_elapsed: Duration,
    pub edge_weights: Vec<i64>,
}

#[derive(Debug)]
pub enum BuildError {
    Watchman(String),
    Plan(PlanError),
    Exec(String),
    SeedWeights(String),
    Dyndep(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Watchman(msg) => write!(f, "watchman sync failed: {msg}"),
            Self::Plan(err) => write!(f, "{err}"),
            Self::Exec(msg) => write!(f, "{msg}"),
            Self::SeedWeights(msg) => write!(f, "{msg}"),
            Self::Dyndep(msg) => write!(f, "dyndep error: {msg}"),
        }
    }
}

impl std::error::Error for BuildError {}

pub fn guess_parallelism() -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    match cpus {
        0 | 1 => 2,
        2 => 3,
        n => n + 2,
    }
}

pub fn run_build(
    graph: &mut Graph,
    db: &mut BuildDb,
    opts: &RunOptions,
) -> Result<BuildSummary, BuildError> {
    let mut exec = LocalExecutor::new();
    run_build_with_executor(graph, db, opts, &mut exec)
}

pub fn run_build_with_executor<E: Executor>(
    graph: &mut Graph,
    db: &mut BuildDb,
    opts: &RunOptions,
    executor: &mut E,
) -> Result<BuildSummary, BuildError> {
    let dyndep_files = collect_dyndep_edges(graph);
    if !dyndep_files.is_empty() {
        for (dd_path, edges) in &dyndep_files {
            let full = resolve_build_path(&opts.base_dir, dd_path);
            if full.exists() {
                load_dyndep_for_edges(graph, &full, edges)?;
            }
        }
    }

    let plan_start = Instant::now();
    let wanted_edges = collect_wanted_subgraph(graph, &opts.targets).map_err(BuildError::Plan)?;
    let mut hfs = HashFs::new(opts.base_dir.clone(), graph.node_count(), opts.use_digests);
    hfs.link_paths(graph, db);
    let (wanted_nodes, wanted_db_paths) = collect_sync_scope(graph, &hfs, db, &wanted_edges);
    let pre_plan_elapsed = plan_start.elapsed();

    let sync_start = Instant::now();
    let scope = SyncScope {
        wanted_nodes: &wanted_nodes,
        wanted_db_paths: &wanted_db_paths,
    };
    let sync_report = hfs
        .sync_scoped(graph, db, opts.watchman, Some(&scope))
        .map_err(|err| BuildError::Watchman(err.to_string()))?;
    hfs.compute_fingerprints(graph, db);
    let sync_elapsed = sync_start.elapsed();

    let dirty_start = Instant::now();
    let plan = compute_plan_for_edges(graph, &hfs, db, wanted_edges, opts.explain)
        .map_err(BuildError::Plan)?;
    let plan_elapsed = pre_plan_elapsed + dirty_start.elapsed();

    if opts.explain {
        for item in &plan.explanations {
            eprintln!("jonin explain: {}", item.reason);
        }
    }

    let should_checkpoint_clock = sync_report.pre_build_clock.is_some()
        && (db.watchman_clock.is_none()
            || sync_report.state_changed_count > 0
            || sync_report.watchman_changed_count > 64
            || !sync_report.invalidated_db_paths.is_empty());
    let mut db_dirty = should_checkpoint_clock
        || !db.has_file_states()
        || (opts.use_digests && sync_report.state_changed_count > 0);
    if db_dirty {
        hfs.export_to_db(graph, db, &sync_report);
    }

    let mut events = EventEmitter::new(opts.event_format);

    if plan.dirty_edges.is_empty() {
        if opts.print_no_work {
            if events.is_enabled() {
                events.emit_plan(0, plan.wanted_edges.len());
                events.emit_done(0, 0, 0);
            } else if !opts.quiet {
                println!("ninja: no work to do.");
            }
        }
        return Ok(BuildSummary {
            plan,
            sync_report,
            edges_run: 0,
            failures: 0,
            exit_code: 0,
            db_dirty,
            sync_elapsed,
            plan_elapsed,
            build_elapsed: Duration::ZERO,
            edge_weights: Vec::new(),
        });
    }

    events.emit_plan(plan.dirty_edges.len(), plan.wanted_edges.len());

    let seed_log = load_seed_weights(graph, opts)?;
    let edge_weights =
        compute_critical_path_weights(graph, &plan.wanted_edges, opts.edge_weighting, |g, edge| {
            edge_prev_elapsed_ms(g, &hfs, db, seed_log.as_ref(), edge)
        });

    if opts.dry_run {
        if events.is_enabled() {
            events.emit_done(0, 0, 0);
        } else {
            let mut printer = StatusPrinter::new(opts.quiet, true);
            let mut cmd = String::new();
            let total = plan.dirty_edges.len();
            for (i, &edge) in plan.dirty_edges.iter().enumerate() {
                format_status_line(graph, edge, opts.verbose, &mut cmd);
                printer.print_status(
                    ProgressSnapshot {
                        started: i + 1,
                        finished: i + 1,
                        running: 0,
                        total,
                        elapsed: Duration::ZERO,
                    },
                    &cmd,
                );
            }
            printer.finish();
        }
        return Ok(BuildSummary {
            plan,
            sync_report,
            edges_run: 0,
            failures: 0,
            exit_code: 0,
            db_dirty,
            sync_elapsed,
            plan_elapsed,
            build_elapsed: Duration::ZERO,
            edge_weights,
        });
    }

    let build_start = Instant::now();
    let explicit_jobs = opts.jobs.is_some();
    let parallelism = match opts.jobs {
        Some(0) => usize::MAX,
        Some(n) => n,
        None => guess_parallelism(),
    };
    let enable_pool =
        opts.jobserver_pool || graph.lookup_top_level_var("enable_jobserver_pool") == Some("1");

    let (pool, mut jobserver_client, child_env) = setup_jobserver(
        parallelism,
        explicit_jobs,
        enable_pool,
        opts.verbose,
        opts.quiet,
    );
    if let Some(client) = jobserver_client.as_mut() {
        let _ = client.wake_on_token(executor.waker());
    }

    let mut sched = ReadyScheduler::from_dirty_edges(graph, &plan.dirty_edges, edge_weights);
    let mut buckets = vec![Bucket::Light; graph.edge_count()];
    for &edge in &plan.dirty_edges {
        let mut peak_rss = 0u64;
        for &out_nid in graph.edge_all_outputs(edge) {
            if let Some(rec) = node_record(graph, &hfs, db, out_nid) {
                peak_rss = peak_rss.max(rec.peak_rss_bytes);
            }
        }
        let prev_ms = edge_prev_elapsed_ms(graph, &hfs, db, seed_log.as_ref(), edge);
        buckets[edge.0 as usize] = bucket_for_edge(peak_rss, prev_ms);
    }
    let max_heavy_yellow = (parallelism / 4).max(1);
    sched.set_edge_buckets(buckets, max_heavy_yellow);
    let mut mem_monitor = MemoryMonitor::default();

    let mut total = plan.dirty_edges.len();
    let max_failures = if opts.keep_going == 0 {
        usize::MAX
    } else {
        opts.keep_going
    };

    let mut in_flight: HashMap<EdgeId, InFlight> = HashMap::new();
    let mut interrupted_edges: Vec<EdgeId> = Vec::new();
    let mut edges_started = 0usize;
    let mut edges_run = 0usize;
    let mut failures = 0usize;
    let mut exit_code = 0i32;
    let mut printer = StatusPrinter::new(opts.quiet || events.is_enabled(), opts.verbose);
    let mut status_label = String::new();

    let mut ninja_log_updates: Vec<NinjaLogEntry> = Vec::new();
    let mut deps_updates: Vec<(String, i64, Vec<String>)> = Vec::new();
    let state_dir = resolve_state_dir(&opts.base_dir, graph);
    let mut deps_log = DepsLogAppender::new(state_dir.join(".ninja_deps"));
    let mut last_checkpoint = Instant::now();
    let mut db_writer: Option<thread::JoinHandle<()>> = None;
    let mut command_interrupted = false;

    while sched.remaining() > 0 && !interrupted() && !command_interrupted {
        sched.pressure = mem_monitor.sample();
        let mut token_starved = false;
        while failures < max_failures && sched.has_ready() {
            let slot = if let Some(client) = jobserver_client.as_mut() {
                let Some(s) = client.try_acquire() else {
                    token_starved = true;
                    break;
                };
                Some(s)
            } else {
                if sched.active_count() >= parallelism {
                    break;
                }
                None
            };

            let Some(edge) = sched.pop_next() else {
                if let (Some(client), Some(s)) = (jobserver_client.as_mut(), slot) {
                    client.release(s);
                }
                break;
            };

            let spec = build_action_spec(graph, edge, opts, &child_env, hfs.extra_states());
            in_flight.insert(
                edge,
                InFlight {
                    slot,
                    started: Instant::now(),
                    label: String::new(),
                },
            );

            if let Err(err) = executor.submit(spec) {
                if let (Some(client), Some(s)) = (
                    jobserver_client.as_mut(),
                    in_flight.remove(&edge).and_then(|entry| entry.slot),
                ) {
                    client.release(s);
                }
                let mut cmd_for_fail = String::new();
                graph.expand_edge_var(edge, "command", &mut cmd_for_fail);
                sched.mark_failed(graph, edge);
                failures += 1;
                exit_code = 1;
                if events.is_enabled() {
                    format_status_line(graph, edge, opts.verbose, &mut status_label);
                    let outs: Vec<&str> = graph
                        .edge_all_outputs(edge)
                        .iter()
                        .map(|&n| graph.node_path(n))
                        .collect();
                    let err_msg = format!("jonin: error: submit failed: {err}\n");
                    events.emit_finish(&FinishEvent {
                        edge,
                        desc: &status_label,
                        outputs: &outs,
                        command: Some(&cmd_for_fail),
                        exit_code: 1,
                        elapsed_ms: build_start.elapsed().as_millis() as u64,
                        duration_ms: 0,
                        peak_rss_bytes: 0,
                        started: edges_started,
                        finished: edges_run,
                        running: sched.active_count(),
                        total,
                        restat_pruned: 0,
                        stdout: "",
                        stderr: &err_msg,
                    });
                } else {
                    printer.flush_before_output();
                    eprintln!("jonin: error: submit failed: {err}");
                }
            } else {
                edges_started += 1;
                if printer.is_multiline() || events.is_enabled() {
                    format_status_line(graph, edge, opts.verbose, &mut status_label);
                }
                if printer.is_multiline() {
                    if let Some(entry) = in_flight.get_mut(&edge) {
                        entry.label.clone_from(&status_label);
                    }
                }
                if events.is_enabled() {
                    let outs: Vec<&str> = graph
                        .edge_all_outputs(edge)
                        .iter()
                        .map(|&n| graph.node_path(n))
                        .collect();
                    events.emit_start(&StartEvent {
                        edge,
                        desc: &status_label,
                        outputs: &outs,
                        elapsed_ms: build_start.elapsed().as_millis() as u64,
                        started: edges_started,
                        finished: edges_run,
                        running: sched.active_count(),
                        total,
                    });
                }
            }
        }

        if printer.is_multiline() {
            render_multiline_snapshot(
                &mut printer,
                &in_flight,
                ProgressSnapshot {
                    started: edges_started,
                    finished: edges_run,
                    running: sched.active_count(),
                    total,
                    elapsed: build_start.elapsed(),
                },
                false,
            );
        }

        if sched.active_count() == 0 {
            if failures >= max_failures {
                break;
            }
            if jobserver_client.is_some() && sched.has_ready() {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            break;
        }

        let token_wakes = jobserver_client.as_ref().is_some_and(|client| {
            if token_starved {
                client.request_token()
            } else {
                client.cancel_request();
                false
            }
        });
        let poll_timeout = if jobserver_client.is_some()
            && sched.has_ready()
            && failures < max_failures
            && !token_wakes
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(100)
        };
        let completed = executor
            .poll_completed(Some(poll_timeout))
            .map_err(|err| BuildError::Exec(err.to_string()))?;

        for res in completed {
            let edge = res.edge;
            command_interrupted |= res.exit_code == EXIT_INTERRUPTED;
            if interrupted() || command_interrupted {
                if let (Some(client), Some(s)) = (
                    jobserver_client.as_mut(),
                    in_flight.remove(&edge).and_then(|entry| entry.slot),
                ) {
                    client.release(s);
                }
                interrupted_edges.push(edge);
                continue;
            }
            if let (Some(client), Some(s)) = (
                jobserver_client.as_mut(),
                in_flight.remove(&edge).and_then(|entry| entry.slot),
            ) {
                client.release(s);
            }
            let mut cmd = String::new();
            if res.exit_code != 0 || opts.verbose {
                graph.expand_edge_var(edge, "command", &mut cmd);
            }
            edges_run += 1;

            format_status_line(graph, edge, opts.verbose, &mut status_label);
            let elapsed_now = build_start.elapsed();
            if !events.is_enabled() {
                printer.print_status(
                    ProgressSnapshot {
                        started: edges_started,
                        finished: edges_run,
                        running: sched.active_count().saturating_sub(1),
                        total,
                        elapsed: elapsed_now,
                    },
                    &status_label,
                );

                if !res.stdout.is_empty() || !res.stderr.is_empty() {
                    printer.flush_before_output();
                }
                if !res.stdout.is_empty() {
                    let text = String::from_utf8_lossy(&res.stdout);
                    print!("{text}");
                    if !text.ends_with('\n') {
                        println!();
                    }
                }
                if !res.stderr.is_empty() {
                    let text = String::from_utf8_lossy(&res.stderr);
                    eprint!("{text}");
                    if !text.ends_with('\n') {
                        eprintln!();
                    }
                }
            }

            if res.exit_code != 0 {
                sched.mark_failed(graph, edge);
                failures += 1;
                exit_code = res.exit_code;
                if let Some(&primary) = graph.edge_all_outputs(edge).first() {
                    db.remove_record(graph.node_path(primary));
                    db_dirty = true;
                }
                let outs: Vec<&str> = graph
                    .edge_all_outputs(edge)
                    .iter()
                    .map(|&n| graph.node_path(n))
                    .collect();
                if events.is_enabled() {
                    let out_str = String::from_utf8_lossy(&res.stdout);
                    let err_str = String::from_utf8_lossy(&res.stderr);
                    events.emit_finish(&FinishEvent {
                        edge,
                        desc: &status_label,
                        outputs: &outs,
                        command: Some(&cmd),
                        exit_code: res.exit_code,
                        elapsed_ms: elapsed_now.as_millis() as u64,
                        duration_ms: res.duration.as_millis() as u64,
                        peak_rss_bytes: res.peak_rss_bytes,
                        started: edges_started,
                        finished: edges_run,
                        running: sched.active_count(),
                        total,
                        restat_pruned: 0,
                        stdout: &out_str,
                        stderr: &err_str,
                    });
                } else {
                    printer.flush_before_output();
                    eprintln!("FAILED: [code={}] {}", res.exit_code, outs.join(" "));
                    eprintln!("{cmd}");
                }
                continue;
            }

            db_dirty = true;
            let ei = edge.0 as usize;
            let outputs = graph.edge_all_outputs(edge);
            let explicit_and_implicit =
                (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
            let non_order_inputs = &graph.edge_all_inputs(edge)[..explicit_and_implicit];

            let canonical_deps = res.discovered_deps;
            let dep_ids: Vec<DbPathId> = canonical_deps
                .iter()
                .map(|dep| db.intern_path(dep))
                .collect();
            let mut dep_fingerprints = res.dep_fingerprints;
            if dep_fingerprints.len() != canonical_deps.len() {
                dep_fingerprints = canonical_deps
                    .iter()
                    .map(|dep| {
                        hfs.stat_extra(dep).map_or_else(
                            |_| file_fingerprint(dep, CachedFileState::default()),
                            |(_, fingerprint)| fingerprint,
                        )
                    })
                    .collect();
            }
            for ((fingerprint, &dep_id), dep) in dep_fingerprints
                .iter_mut()
                .zip(&dep_ids)
                .zip(&canonical_deps)
            {
                match hfs.node_for_db_path(graph, db, dep_id) {
                    Some(node) if hfs.node_state(node).is_some() => {
                        *fingerprint = hfs.node_fingerprint(graph, node);
                    }
                    _ => hfs.adopt_dep_state(dep_id, dep, *fingerprint),
                }
            }

            let mut hash_cmd = String::new();
            expand_hash_command(graph, edge, &mut hash_cmd);
            let end_ms = build_start.elapsed().as_millis() as u32;
            let dur_ms = res.duration.as_millis() as u32;
            let start_ms = end_ms.saturating_sub(dur_ms);
            let cmd_hash = ninja_command_hash(&hash_cmd);

            let mut primary_out_mtime = 0i64;
            for (idx, &(nid, raw_st)) in res.output_states.iter().enumerate() {
                let out_path = graph.node_path(nid);
                let st = hfs.update_node_state(nid, out_path, raw_st);
                if idx == 0 {
                    primary_out_mtime = st.mtime_nanos;
                }
                db.set_file_state(out_path, to_cached(st));
                let ninja_mtime = unix_nanos_to_ninja_mtime(st.mtime_nanos);
                ninja_log_updates.push(NinjaLogEntry {
                    start_ms,
                    end_ms,
                    mtime: ninja_mtime,
                    output: out_path.to_owned(),
                    command_hash: cmd_hash,
                });
            }

            let alias_inputs = phony_alias_inputs(graph, &hfs, non_order_inputs);
            let build_hash = compute_build_hash(
                &hash_cmd,
                outputs.iter().map(|&n| graph.node_path(n)),
                non_order_inputs
                    .iter()
                    .chain(&alias_inputs)
                    .chain(digested_outputs(&hfs, outputs))
                    .map(|&n| hfs.node_fingerprint(graph, n)),
                dep_fingerprints,
            );

            if let Some(&primary_node) = outputs.first() {
                let primary_out = graph.node_path(primary_node).to_owned();
                if graph.edge_flags[ei] & edge_flags::HAS_DEPS != 0 {
                    deps_updates.push((
                        primary_out.clone(),
                        unix_nanos_to_ninja_mtime(primary_out_mtime),
                        canonical_deps,
                    ));
                }
                db.insert_record(
                    &primary_out,
                    BuildRecord {
                        hash: build_hash,
                        command_hash: cmd_hash,
                        output_mtime_nanos: primary_out_mtime,
                        discovered_deps: dep_ids,
                        duration_ms: dur_ms,
                        peak_rss_bytes: res.peak_rss_bytes,
                    },
                );
            }

            if !dyndep_files.is_empty() {
                let out_paths: Vec<String> = graph
                    .edge_all_outputs(edge)
                    .iter()
                    .map(|&n| graph.node_path(n).to_owned())
                    .collect();
                for out_rel in out_paths {
                    if let Some(target_edges) = dyndep_files.get(&out_rel) {
                        let full = resolve_build_path(&opts.base_dir, &out_rel);
                        if full.exists() {
                            let old_inputs: Vec<Vec<jonin_graph::NodeId>> = target_edges
                                .iter()
                                .map(|&target| graph.edge_all_inputs(target).to_vec())
                                .collect();
                            let added = load_dyndep_for_edges(graph, &full, target_edges)?;
                            for (&target, old) in target_edges.iter().zip(&old_inputs) {
                                sched.add_inputs(graph, target, old);
                            }
                            for nid in added {
                                let p = graph.node_path(nid).to_owned();
                                let _ = hfs.stat(nid, &p);
                            }
                        }
                    }
                }
            }

            let restat_pruned = sched.mark_finished_unchanged(graph, edge, |dep| {
                is_edge_self_clean(graph, &hfs, db, dep)
            });
            total = total.saturating_sub(restat_pruned);

            if last_checkpoint.elapsed() >= opts.checkpoint_interval {
                write_logs(
                    &state_dir,
                    &mut deps_log,
                    &mut ninja_log_updates,
                    &mut deps_updates,
                );
                hfs.export_to_db(graph, db, &sync_report);
                if let Some(writer) = db_writer.take() {
                    let _ = writer.join();
                }
                let encoded = db.encode();
                let db_path = state_dir.join(".jonin_db");
                db_writer = Some(thread::spawn(move || {
                    if let Err(err) = BuildDb::write_encoded(&db_path, &encoded) {
                        eprintln!("jonin: warning: writing {}: {err}", db_path.display());
                    }
                }));
                last_checkpoint = Instant::now();
            }

            if events.is_enabled() {
                let outs: Vec<&str> = graph
                    .edge_all_outputs(edge)
                    .iter()
                    .map(|&n| graph.node_path(n))
                    .collect();
                let out_str = String::from_utf8_lossy(&res.stdout);
                let err_str = String::from_utf8_lossy(&res.stderr);
                events.emit_finish(&FinishEvent {
                    edge,
                    desc: &status_label,
                    outputs: &outs,
                    command: opts.verbose.then_some(cmd.as_str()),
                    exit_code: 0,
                    elapsed_ms: elapsed_now.as_millis() as u64,
                    duration_ms: res.duration.as_millis() as u64,
                    peak_rss_bytes: res.peak_rss_bytes,
                    started: edges_started,
                    finished: edges_run,
                    running: sched.active_count(),
                    total,
                    restat_pruned,
                    stdout: &out_str,
                    stderr: &err_str,
                });
            }
        }
    }

    if printer.is_multiline() {
        render_multiline_snapshot(
            &mut printer,
            &in_flight,
            ProgressSnapshot {
                started: edges_started,
                finished: edges_run,
                running: 0,
                total,
                elapsed: build_start.elapsed(),
            },
            true,
        );
    }
    printer.finish();
    events.emit_done(
        edges_run,
        failures,
        build_start.elapsed().as_millis() as u64,
    );
    if let Some(client) = jobserver_client.as_mut() {
        for entry in in_flight.values_mut() {
            if let Some(s) = entry.slot.take() {
                client.release(s);
            }
        }
    }
    drop(jobserver_client);
    drop(pool);

    let was_interrupted = interrupted() || command_interrupted;
    if was_interrupted {
        interrupted_edges.extend(in_flight.keys());
        for _ in 0..50 {
            if in_flight.is_empty() {
                break;
            }
            let finished = executor
                .poll_completed(Some(Duration::from_millis(100)))
                .unwrap_or_default();
            for res in finished {
                in_flight.remove(&res.edge);
            }
        }
        for &edge in &interrupted_edges {
            remove_interrupted_outputs(graph, &hfs, &opts.base_dir, edge);
        }
        exit_code = EXIT_INTERRUPTED;
    }
    let stuck = exit_code == 0 && sched.remaining() > 0;
    if stuck {
        eprintln!("jonin: error: stuck [this is a bug]");
        exit_code = 1;
    }
    if exit_code != 0 && !stuck && !events.is_enabled() {
        let why = if was_interrupted {
            "interrupted by user"
        } else if failures < max_failures {
            "cannot make progress due to previous errors"
        } else if max_failures > 1 {
            "subcommands failed"
        } else {
            "subcommand failed"
        };
        println!("ninja: build stopped: {why}.");
    }

    if let Some(writer) = db_writer.take() {
        let _ = writer.join();
    }
    write_logs(
        &state_dir,
        &mut deps_log,
        &mut ninja_log_updates,
        &mut deps_updates,
    );
    if edges_run > 0 {
        let log_path = state_dir.join(".ninja_log");
        if let Err(err) = NinjaLog::recompact_if_bloated(&log_path) {
            eprintln!("jonin: warning: writing {}: {err}", log_path.display());
        }
    }

    if db_dirty {
        hfs.export_to_db(graph, db, &sync_report);
    }

    Ok(BuildSummary {
        plan,
        sync_report,
        edges_run,
        failures,
        exit_code,
        db_dirty,
        sync_elapsed,
        plan_elapsed,
        build_elapsed: build_start.elapsed(),
        edge_weights: sched.edge_weights().to_vec(),
    })
}

fn write_logs(
    state_dir: &Path,
    deps_log: &mut DepsLogAppender,
    ninja_log_updates: &mut Vec<NinjaLogEntry>,
    deps_updates: &mut Vec<(String, i64, Vec<String>)>,
) {
    let log_path = state_dir.join(".ninja_log");
    let deps_path = state_dir.join(".ninja_deps");
    let written = std::fs::create_dir_all(state_dir)
        .map_err(|err| (state_dir, err))
        .and_then(|()| {
            NinjaLog::append_entries_v7(&log_path, ninja_log_updates)
                .map_err(|err| (log_path.as_path(), err))
        })
        .and_then(|()| {
            deps_log
                .append(deps_updates)
                .map_err(|err| (deps_path.as_path(), err))
        });
    if let Err((path, err)) = written {
        eprintln!("jonin: warning: writing {}: {err}", path.display());
    }
    ninja_log_updates.clear();
    deps_updates.clear();
}

/// Remove what an interrupted command may have half written: every output it changed, and
/// every output plus the depfile when the edge has one.
fn remove_interrupted_outputs(graph: &Graph, hfs: &HashFs, base_dir: &Path, edge: EdgeId) {
    let mut depfile = String::new();
    let has_depfile = graph.expand_edge_var(edge, "depfile", &mut depfile) && !depfile.is_empty();
    for &out in graph.edge_all_outputs(edge) {
        let path = base_dir.join(graph.node_path(out));
        let before = hfs.node_state(out).unwrap_or_default();
        let changed = jonin_fs::stat_path(&path).is_ok_and(|now| {
            now.exists && (!before.exists || now.mtime_nanos != before.mtime_nanos)
        });
        if has_depfile || changed {
            let _ = std::fs::remove_file(&path);
        }
    }
    if has_depfile {
        let _ = std::fs::remove_file(base_dir.join(&depfile));
    }
}

fn setup_jobserver(
    parallelism: usize,
    explicit_jobs: bool,
    enable_pool: bool,
    verbose: bool,
    quiet: bool,
) -> (
    Option<JobserverPool>,
    Option<JobserverClient>,
    Vec<(String, String)>,
) {
    let external_flags = env::var("MAKEFLAGS").ok();
    let external_auth = external_flags.as_deref().and_then(parse_makeflags);

    if let Some(ref auth) = external_auth {
        if *auth != JobserverAuth::Disabled {
            if explicit_jobs && !enable_pool {
                return (None, None, Vec::new());
            }
            match connect_from_auth(auth) {
                Ok(Some(client)) => {
                    if !quiet && verbose {
                        eprintln!(
                            "jonin: jobserver mode detected: {}",
                            external_flags.as_deref().unwrap_or("")
                        );
                    }
                    return (None, Some(client), Vec::new());
                }
                Ok(None) => {}
                Err(err) => {
                    if !quiet {
                        eprintln!("jonin: warning: ignoring jobserver: {err}");
                    }
                }
            }
        }
    }

    if enable_pool && parallelism > 1 && parallelism < usize::MAX {
        match JobserverPool::create(parallelism) {
            Ok(pool) => {
                let makeflags = pool.makeflags_value();
                if verbose && !quiet {
                    eprintln!("jonin: creating jobserver pool for {parallelism} parallel jobs");
                }
                let client = create_local_client_from_pool(&pool).ok();
                return (
                    Some(pool),
                    client,
                    vec![(String::from("MAKEFLAGS"), makeflags)],
                );
            }
            Err(err) => {
                if !quiet {
                    eprintln!("jonin: warning: jobserver pool creation failed: {err}");
                }
            }
        }
    }

    (None, None, Vec::new())
}

fn load_seed_weights(graph: &Graph, opts: &RunOptions) -> Result<Option<NinjaLog>, BuildError> {
    let path_buf = opts.seed_edge_weights.clone().or_else(|| {
        graph
            .lookup_top_level_var("seed_edge_weights")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    });
    let Some(path) = path_buf else {
        return Ok(None);
    };
    let full = if path.is_absolute() {
        path
    } else {
        opts.base_dir.join(path)
    };
    match NinjaLog::load(&full, false) {
        Ok((log, LogLoadStatus::Loaded)) => Ok(Some(log)),
        Ok((_, LogLoadStatus::NotFound)) => {
            if !opts.quiet {
                eprintln!(
                    "jonin: warning: seed edge weights file not found: {}",
                    full.display()
                );
            }
            Ok(None)
        }
        Ok((_, LogLoadStatus::UnsupportedVersion(v))) => {
            if !opts.quiet {
                eprintln!(
                    "jonin: warning: ignoring seed edge weights {} (unsupported version {v})",
                    full.display()
                );
            }
            Ok(None)
        }
        Err(err) => Err(BuildError::SeedWeights(format!(
            "loading seed edge weights {}: {err}",
            full.display()
        ))),
    }
}

fn edge_prev_elapsed_ms(
    graph: &Graph,
    hfs: &HashFs,
    db: &BuildDb,
    seed: Option<&NinjaLog>,
    edge: EdgeId,
) -> i64 {
    for &out_node in graph.edge_all_outputs(edge) {
        if let Some(rec) = node_record(graph, hfs, db, out_node) {
            if rec.duration_ms > 0 {
                return i64::from(rec.duration_ms);
            }
        }
        if let Some(entry) = seed.and_then(|s| s.lookup(graph.node_path(out_node))) {
            return i64::from(entry.elapsed_ms());
        }
    }
    -1
}

fn render_multiline_snapshot(
    printer: &mut StatusPrinter,
    in_flight: &HashMap<EdgeId, InFlight>,
    snap: ProgressSnapshot,
    force: bool,
) {
    let now = Instant::now();
    let mut active: Vec<ActiveTaskDisplay<'_>> = in_flight
        .values()
        .map(|entry| ActiveTaskDisplay {
            label: entry.label.as_str(),
            elapsed: now.saturating_duration_since(entry.started),
        })
        .collect();
    active.sort_by(|a, b| b.elapsed.cmp(&a.elapsed).then_with(|| a.label.cmp(b.label)));
    printer.render_active(snap, &active, force);
}

fn format_status_line(graph: &Graph, edge: EdgeId, verbose: bool, out: &mut String) {
    if verbose {
        graph.expand_edge_var(edge, "command", out);
        return;
    }
    if !graph.expand_edge_var(edge, "description", out) || out.is_empty() {
        graph.expand_edge_var(edge, "command", out);
    }
}

fn build_action_spec(
    graph: &Graph,
    edge: EdgeId,
    opts: &RunOptions,
    env_overrides: &[(String, String)],
    dep_states: Arc<ExtraStates>,
) -> ActionSpec {
    let mut command = String::new();
    graph.expand_edge_var(edge, "command", &mut command);

    let mut rsp_path = String::new();
    let rspfile = if graph.expand_edge_var(edge, "rspfile", &mut rsp_path) && !rsp_path.is_empty() {
        let mut content = String::new();
        graph.expand_edge_var(edge, "rspfile_content", &mut content);
        Some((rsp_path, content))
    } else {
        None
    };

    let mut deps_kind = String::new();
    let mut depfile = String::new();
    let dep_mode = if graph.expand_edge_var(edge, "deps", &mut deps_kind) && deps_kind == "msvc" {
        let mut prefix = String::new();
        let opt_prefix =
            if graph.expand_edge_var(edge, "msvc_deps_prefix", &mut prefix) && !prefix.is_empty() {
                Some(prefix)
            } else {
                None
            };
        DepMode::Msvc { prefix: opt_prefix }
    } else if graph.expand_edge_var(edge, "depfile", &mut depfile) && !depfile.is_empty() {
        DepMode::Gcc {
            depfile,
            keep_depfile: opts.keep_depfile,
        }
    } else {
        DepMode::None
    };

    let outputs = graph
        .edge_all_outputs(edge)
        .iter()
        .map(|&nid| (nid, graph.node_path(nid).to_owned()))
        .collect();

    let ei = edge.0 as usize;
    let pool = graph.edge_pool[ei];
    let is_console = opts.event_format == EventFormat::None
        && (pool == PoolId::CONSOLE || (graph.edge_flags[ei] & edge_flags::CONSOLE != 0));
    let restat = graph.edge_flags[ei] & edge_flags::RESTAT != 0;

    ActionSpec {
        edge,
        command,
        working_dir: opts.base_dir.clone(),
        pool,
        is_console,
        outputs,
        rspfile,
        keep_rsp: opts.keep_rsp,
        dep_mode,
        restat,
        env_overrides: env_overrides.to_vec(),
        path_style: graph.path_style,
        digest_outputs: opts.use_digests,
        dep_states: Some(dep_states),
    }
}

fn collect_dyndep_edges(graph: &Graph) -> HashMap<String, Vec<EdgeId>> {
    let mut map: HashMap<String, Vec<EdgeId>> = HashMap::new();
    let mut scratch = String::new();
    for e in 0..graph.edge_count() {
        if graph.edge_flags[e] & edge_flags::HAS_DYNDEP == 0 {
            continue;
        }
        let eid = EdgeId(e as u32);
        if graph.expand_edge_var(eid, "dyndep", &mut scratch) && !scratch.is_empty() {
            let canon = canonicalize_path(&scratch, graph.path_style).into_owned();
            map.entry(canon).or_default().push(eid);
        }
    }
    map
}

fn load_dyndep_for_edges(
    graph: &mut Graph,
    dyndep_full_path: &Path,
    expected_edges: &[EdgeId],
) -> Result<Vec<jonin_graph::NodeId>, BuildError> {
    let entries =
        parse_dyndep_file(dyndep_full_path).map_err(|err| BuildError::Dyndep(err.to_string()))?;
    let mut updates = Vec::new();
    for entry in entries {
        let Some(first_out) = entry.outputs.first() else {
            continue;
        };
        let Some(out_nid) = graph.find_node(first_out) else {
            continue;
        };
        let Some(edge) = graph.node_in_edge(out_nid) else {
            continue;
        };
        if !expected_edges.contains(&edge) {
            continue;
        }
        updates.push((
            edge,
            entry.implicit_inputs,
            entry.implicit_outputs,
            entry.restat,
        ));
    }
    graph
        .apply_dyndep_entries(&updates)
        .map_err(|err| BuildError::Dyndep(err.to_string()))
}

fn resolve_build_path(base_dir: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

/// Resolve the directory holding `.ninja_log`, `.ninja_deps`, and `.jonin_db`,
/// honoring the top level `builddir` manifest variable when set.
pub fn resolve_state_dir(base_dir: &Path, graph: &Graph) -> PathBuf {
    if let Some(bd) = graph
        .lookup_top_level_var("builddir")
        .filter(|s| !s.is_empty())
    {
        resolve_build_path(base_dir, bd)
    } else {
        base_dir.to_path_buf()
    }
}

pub fn check_manifest_needs_rebuild(
    graph: &Graph,
    base_dir: &Path,
    manifest: &Path,
) -> Option<String> {
    let rel = manifest.to_str()?;
    let full = if manifest.is_absolute() {
        manifest.to_path_buf()
    } else {
        base_dir.join(manifest)
    };
    let (target, node) = if let Some(n) = graph.find_node(rel) {
        (rel.to_owned(), n)
    } else {
        let full_str = full.to_str()?;
        let n = graph.find_node(full_str)?;
        (graph.node_path(n).to_owned(), n)
    };
    let _edge = graph.node_in_edge(node)?;
    let _st = stat_path(&full).ok()?;
    Some(target)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread;

    use jonin_parse::parse_str;

    use super::*;

    #[test]
    fn end_to_end_clean_null_and_incremental_build() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-build-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");
        fs::write(dir.join("b.txt"), b"v1").expect("write b.txt");

        let copy_cmd = if cfg!(windows) {
            "copy /y $in $out > nul"
        } else {
            "cp $in $out"
        };
        let concat_cmd = if cfg!(windows) {
            "copy /y /b a.mid+b.mid $out > nul"
        } else {
            "cat $in > $out"
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule merge\n  command = {concat_cmd}\nbuild a.mid: cp a.txt\nbuild b.mid: cp b.txt\nbuild final.out: merge a.mid b.mid\ndefault final.out\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            jobserver_pool: true,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("clean build");
        assert_eq!(r1.failures, 0);
        assert_eq!(r1.edges_run, 3);
        assert_eq!(
            fs::read(dir.join("final.out")).expect("read final"),
            b"v1v1"
        );

        // Null build should run 0 edges.
        let r2 = run_build(&mut graph, &mut db, &opts).expect("null build");
        assert_eq!(r2.failures, 0);
        assert_eq!(r2.edges_run, 0);

        // Edit only a.txt -> should rebuild a.mid and final.out (2 edges), not b.mid.
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.txt"), b"v2").expect("edit a.txt");
        let r3 = run_build(&mut graph, &mut db, &opts).expect("incremental build");
        assert_eq!(r3.failures, 0);
        assert_eq!(r3.edges_run, 2);
        assert_eq!(
            fs::read(dir.join("final.out")).expect("read final 2"),
            b"v2v1"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_tracks_discovered_deps_inside_and_outside_the_graph() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-deps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");
        fs::write(dir.join("src.c"), b"v1").expect("write src.c");
        fs::write(dir.join("inc.h"), b"v1").expect("write inc.h");

        let (copy_cmd, cc_cmd) = if cfg!(windows) {
            (
                "copy /y $in $out > nul",
                "cmd /c \"echo x> $out & echo $out: inc.h gen.h> $out.d\"",
            )
        } else {
            (
                "cp $in $out",
                "echo x > $out && echo \"$out: inc.h gen.h\" > $out.d",
            )
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule cc\n  command = {cc_cmd}\n  depfile = $out.d\n  deps = gcc\nbuild gen.h: cp a.txt\nbuild obj.o: cc src.c || gen.h\ndefault obj.o\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("clean build");
        assert_eq!((r1.failures, r1.edges_run), (0, 2));
        let r2 = run_build(&mut graph, &mut db, &opts).expect("null build");
        assert_eq!((r2.failures, r2.edges_run), (0, 0));

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("inc.h"), b"v2 longer").expect("edit inc.h");
        let r3 = run_build(&mut graph, &mut db, &opts).expect("header build");
        assert_eq!((r3.failures, r3.edges_run), (0, 1));

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.txt"), b"v3 longer still").expect("edit a.txt");
        let r4 = run_build(&mut graph, &mut db, &opts).expect("generated header build");
        assert_eq!((r4.failures, r4.edges_run), (0, 2));
        let r5 = run_build(&mut graph, &mut db, &opts).expect("null build 2");
        assert_eq!((r5.failures, r5.edges_run), (0, 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_tracks_generated_dep_recorded_by_absolute_path_through_phony_alias() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-abs-dep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");
        fs::write(dir.join("src.c"), b"v1").expect("write src.c");

        let abs_header = dir.join("gen.h").to_string_lossy().replace('\\', "/");
        let alias = abs_header.replace(':', "$:").replace(' ', "$ ");
        let (copy_cmd, cc_cmd) = if cfg!(windows) {
            (
                "copy /y $in $out > nul",
                format!("cmd /c \"echo x> $out & echo $out: {abs_header}> $out.d\""),
            )
        } else {
            (
                "cp $in $out",
                format!("echo x > $out && echo \"$out: {abs_header}\" > $out.d"),
            )
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule cc\n  command = {cc_cmd}\n  depfile = $out.d\n  deps = gcc\nbuild gen.h: cp a.txt\nbuild {alias}: phony gen.h\nbuild headers: phony gen.h\nbuild obj.o: cc src.c || headers\ndefault obj.o\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("clean build");
        assert_eq!((r1.failures, r1.edges_run), (0, 2));
        let r2 = run_build(&mut graph, &mut db, &opts).expect("null build");
        assert_eq!((r2.failures, r2.edges_run), (0, 0));

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.txt"), b"v2 longer").expect("edit a.txt");
        let r3 = run_build(&mut graph, &mut db, &opts).expect("generated header build");
        assert_eq!((r3.failures, r3.edges_run), (0, 2));
        let r4 = run_build(&mut graph, &mut db, &opts).expect("null build 2");
        assert_eq!((r4.failures, r4.edges_run), (0, 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_of_one_target_keeps_an_absolute_generated_dep_clean() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-abs-part-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");
        fs::write(dir.join("src.c"), b"v1").expect("write src.c");

        let abs_header = dir.join("gen.h").to_string_lossy().replace('\\', "/");
        let (copy_cmd, cc_cmd) = if cfg!(windows) {
            (
                "copy /y $in $out > nul",
                format!("cmd /c \"echo x> $out & echo $out: {abs_header}> $out.d\""),
            )
        } else {
            (
                "cp $in $out",
                format!("echo x > $out && echo \"$out: {abs_header}\" > $out.d"),
            )
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule cc\n  command = {cc_cmd}\n  depfile = $out.d\n  deps = gcc\nbuild gen.h: cp a.txt\nbuild obj.o: cc src.c\nbuild all: phony gen.h obj.o\ndefault all\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let mut opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("full build");
        assert_eq!((r1.failures, r1.edges_run), (0, 2));
        opts.targets = vec![String::from("obj.o")];
        let r2 = run_build(&mut graph, &mut db, &opts).expect("one target build");
        assert_eq!((r2.failures, r2.edges_run), (0, 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_reruns_edge_with_always_dirty_phony_input_after_unchanged_upstream() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-always-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");

        let (copy_cmd, keep_cmd) = if cfg!(windows) {
            (
                "copy /y $in $out > nul",
                "cmd /c \"if not exist $out copy /y $in $out > nul\"",
            )
        } else {
            ("cp $in $out", "test -e $out || cp $in $out")
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule keep\n  command = {keep_cmd}\nbuild always: phony\nbuild mid.txt: keep a.txt\nbuild out.txt: cp mid.txt | always\ndefault out.txt\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("clean build");
        assert_eq!((r1.failures, r1.edges_run), (0, 2));
        let r2 = run_build(&mut graph, &mut db, &opts).expect("always dirty build");
        assert_eq!((r2.failures, r2.edges_run), (0, 1));

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.txt"), b"v2 longer").expect("edit a.txt");
        let r3 = run_build(&mut graph, &mut db, &opts).expect("upstream build");
        assert_eq!((r3.failures, r3.edges_run), (0, 2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_saves_state_before_it_ends() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-checkpoint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");

        let (copy_cmd, slow_cmd) = if cfg!(windows) {
            (
                "copy /y $in $out > nul",
                "cmd /c \"ping -n 4 127.0.0.1 > nul & copy /y $in $out > nul\"",
            )
        } else {
            ("cp $in $out", "sleep 3 && cp $in $out")
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nrule slow\n  command = {slow_cmd}\nbuild mid.txt: cp a.txt\nbuild out.txt: slow mid.txt\ndefault out.txt\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            checkpoint_interval: Duration::ZERO,
            ..RunOptions::default()
        };

        let db_path = dir.join(".jonin_db");
        let saved_while_running = thread::scope(|scope| {
            let build = scope.spawn(|| run_build(&mut graph, &mut db, &opts).expect("build"));
            let mut saved = false;
            while !build.is_finished() {
                saved |= db_path.exists();
                thread::sleep(Duration::from_millis(20));
            }
            let summary = build.join().expect("join");
            assert_eq!((summary.failures, summary.edges_run), (0, 2));
            saved
        });
        assert!(saved_while_running);
        let saved = BuildDb::load_file(&db_path)
            .expect("read")
            .expect("present")
            .expect("decode");
        assert!(saved.get_record("mid.txt").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_respects_keep_going_on_failure() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let fail_cmd = if cfg!(windows) { "exit /b 3" } else { "exit 3" };
        let manifest = format!(
            "rule fail\n  command = {fail_cmd}\nbuild f1: fail\nbuild f2: fail\ndefault f1 f2\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            keep_going: 0,
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let summary = run_build(&mut graph, &mut db, &opts).expect("run build");
        assert_eq!(summary.failures, 2);
        assert_eq!(summary.edges_run, 2);
        assert_eq!(summary.exit_code, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_stops_as_interrupted_when_a_command_is_interrupted() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-ctrlc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let interrupted_cmd = if cfg!(windows) {
            "exit /b -1073741510"
        } else {
            "kill -INT $$$$"
        };
        let manifest = format!(
            "rule stop\n  command = {interrupted_cmd}\nbuild f1: stop\nbuild f2: stop\ndefault f1 f2\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            keep_going: 0,
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let summary = run_build(&mut graph, &mut db, &opts).expect("run build");
        assert_eq!(
            (summary.failures, summary.edges_run, summary.exit_code),
            (0, 0, EXIT_INTERRUPTED)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_reruns_an_edge_that_failed_after_writing_its_output() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-failed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let cmd = if cfg!(windows) {
            "cmd /c \"echo x> $out & if exist fail.flag exit /b 1\""
        } else {
            "echo x > $out; test ! -e fail.flag"
        };
        let manifest =
            format!("rule gen\n  command = {cmd}\nbuild out.txt: gen\ndefault out.txt\n");
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };
        let mut db = BuildDb::new();
        let build = |db: &mut BuildDb| {
            let mut graph = parse_str(&manifest).expect("parse");
            let summary = run_build(&mut graph, db, &opts).expect("run build");
            (summary.edges_run, summary.failures)
        };

        assert_eq!(build(&mut db), (1, 0));
        fs::remove_file(dir.join("out.txt")).expect("remove out.txt");
        fs::write(dir.join("fail.flag"), b"").expect("write fail.flag");
        assert_eq!(build(&mut db), (1, 1));
        fs::remove_file(dir.join("fail.flag")).expect("remove fail.flag");
        assert_eq!(build(&mut db), (1, 0));
        assert_eq!(build(&mut db), (0, 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_rebuilds_on_alias_input_and_rspfile_changes() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-alias-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.txt"), b"v1").expect("write a.txt");

        let copy_cmd = if cfg!(windows) {
            "copy /y a.txt $out > nul"
        } else {
            "cp a.txt $out"
        };
        let manifest = |content: &str| {
            format!(
                "rule cp\n  command = {copy_cmd}\n  rspfile = $out.rsp\n  rspfile_content = {content}\nbuild alias: phony a.txt\nbuild out.txt: cp alias\ndefault out.txt\n"
            )
        };

        let mut graph = parse_str(&manifest("one")).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let first = run_build(&mut graph, &mut db, &opts).expect("first build");
        assert_eq!(first.edges_run, 1);
        let null = run_build(&mut graph, &mut db, &opts).expect("null build");
        assert_eq!(null.edges_run, 0);

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.txt"), b"v2").expect("edit a.txt");
        let edited = run_build(&mut graph, &mut db, &opts).expect("build after input edit");
        assert_eq!(edited.edges_run, 1);
        assert_eq!(fs::read(dir.join("out.txt")).expect("read out"), b"v2");

        let mut graph = parse_str(&manifest("two")).expect("parse two");
        let changed = run_build(&mut graph, &mut db, &opts).expect("build after rspfile change");
        assert_eq!(changed.edges_run, 1);
        let null = run_build(&mut graph, &mut db, &opts).expect("null build two");
        assert_eq!(null.edges_run, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_prunes_dependents_of_failed_edge() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let fail_cmd = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
        let ok_cmd = "echo ok > $out";
        let manifest = format!(
            "rule fail\n  command = {fail_cmd}\nrule ok\n  command = {ok_cmd}\nbuild a: fail\nbuild b: ok a\nbuild c: ok\ndefault b c\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            keep_going: 0,
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let summary = run_build(&mut graph, &mut db, &opts).expect("run build");
        assert_eq!(summary.failures, 1);
        assert_eq!(summary.edges_run, 2);
        assert!(!dir.join("b").exists());
        assert!(dir.join("c").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_digest_mode_skips_unchanged_content_touch() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-digest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"same-content").expect("write in.txt");

        let copy_cmd = if cfg!(windows) {
            "copy /y $in $out > nul"
        } else {
            "cp $in $out"
        };
        let manifest = format!(
            "rule cp\n  command = {copy_cmd}\nbuild mid.txt: cp in.txt\nbuild out.txt: cp mid.txt\ndefault out.txt\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            use_digests: true,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("first build");
        assert_eq!(r1.failures, 0);
        assert_eq!(r1.edges_run, 2);

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("in.txt"), b"same-content").expect("rewrite same bytes");
        let r2 = run_build(&mut graph, &mut db, &opts).expect("digest cutoff build");
        assert_eq!(r2.failures, 0);
        assert_eq!(r2.edges_run, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_digest_mode_rebuilds_changed_output() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-digest-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"same-content").expect("write in.txt");

        let copy_cmd = if cfg!(windows) {
            "copy /y $in $out > nul"
        } else {
            "cp $in $out"
        };
        let manifest = format!("rule cp\n  command = {copy_cmd}\nbuild out.txt: cp in.txt\n");

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            quiet: true,
            watchman: WatchmanMode::Off,
            use_digests: true,
            ..RunOptions::default()
        };

        let first = run_build(&mut graph, &mut db, &opts).expect("first build");
        assert_eq!(first.edges_run, 1);
        let null = run_build(&mut graph, &mut db, &opts).expect("null build");
        assert_eq!(null.edges_run, 0);

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("out.txt"), b"same-content").expect("rewrite same bytes");
        let touched = run_build(&mut graph, &mut db, &opts).expect("build after touch");
        assert_eq!(touched.edges_run, 0);

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("out.txt"), b"other-content").expect("overwrite output");
        let changed = run_build(&mut graph, &mut db, &opts).expect("build after overwrite");
        assert_eq!(changed.edges_run, 1);
        assert_eq!(
            fs::read(dir.join("out.txt")).expect("read out"),
            b"same-content"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_loads_seed_edge_weights_from_manifest_var() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-seed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let seed_log =
            "# ninja log v8\n0\t90000\t1\theavy.out\tdeadbeef\n0\t50\t1\tlight.out\tdeadbeef\n";
        fs::write(dir.join("seed.log"), seed_log).expect("write seed");

        let manifest = "seed_edge_weights = seed.log\nenable_jobserver_pool = 1\nrule ok\n  command = echo ok > $out\nbuild light.out: ok\nbuild heavy.out: ok\ndefault light.out heavy.out\n";
        let mut graph = parse_str(manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            dry_run: true,
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let summary = run_build(&mut graph, &mut db, &opts).expect("dry run with seed");
        assert_eq!(summary.plan.dirty_edges.len(), 2);
        assert_eq!(summary.edge_weights[..2], [1, 64]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_restat_prunes_downstream_when_output_unchanged() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-restat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"v1").expect("write in.txt");

        let gen_cmd = if cfg!(windows) {
            "if not exist $out echo fixed > $out"
        } else {
            "test -f $out || echo fixed > $out"
        };
        let copy_cmd = if cfg!(windows) {
            "copy /y $in $out > nul"
        } else {
            "cp $in $out"
        };
        let manifest = format!(
            "rule gen\n  command = {gen_cmd}\n  restat = 1\nrule cp\n  command = {copy_cmd}\nbuild mid.txt: gen in.txt\nbuild final.txt: cp mid.txt\ndefault final.txt\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("initial build");
        assert_eq!(r1.failures, 0);
        assert_eq!(r1.edges_run, 2);

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("in.txt"), b"v2").expect("edit in.txt");
        let r2 = run_build(&mut graph, &mut db, &opts).expect("restat build");
        assert_eq!(r2.failures, 0);
        assert_eq!(r2.edges_run, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_waits_for_the_producer_of_a_dyndep_input() {
        let dir =
            std::env::temp_dir().join(format!("jonin-e2e-dyndep-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"v1").expect("write in.txt");

        let (dd_cmd, slow_cmd, copy_cmd) = if cfg!(windows) {
            (
                "cmd /c \"(echo ninja_dyndep_version = 1& echo build out.txt: dyndep ^| gen.h) > $out\"",
                "cmd /c \"ping -n 2 127.0.0.1 > nul & echo h> $out\"",
                "copy /y gen.h $out > nul",
            )
        } else {
            (
                "printf 'ninja_dyndep_version = 1\\nbuild out.txt: dyndep | gen.h\\n' > $out",
                "sleep 1; echo h > $out",
                "cp gen.h $out",
            )
        };
        let manifest = format!(
            "rule scan\n  command = {dd_cmd}\nrule slow\n  command = {slow_cmd}\nrule cc\n  command = {copy_cmd}\nbuild deps.dd: scan in.txt\nbuild gen.h: slow\nbuild out.txt: cc in.txt || deps.dd\n  dyndep = deps.dd\ndefault out.txt gen.h\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(2),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let summary = run_build(&mut graph, &mut db, &opts).expect("dyndep build");
        assert_eq!(
            (summary.edges_run, summary.failures, summary.exit_code),
            (3, 0, 0)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_loads_dyndep_file_and_tracks_dynamic_input() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-dyndep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"v1").expect("write in.txt");
        fs::write(dir.join("extra.h"), b"h1").expect("write extra.h");

        let dd_cmd = if cfg!(windows) {
            "cmd /c \"(echo ninja_dyndep_version = 1& echo build out.txt: dyndep ^| extra.h) > $out\""
        } else {
            "printf 'ninja_dyndep_version = 1\\nbuild out.txt: dyndep | extra.h\\n' > $out"
        };
        let copy_cmd = if cfg!(windows) {
            "copy /y $in $out > nul"
        } else {
            "cp $in $out"
        };
        let manifest = format!(
            "rule scan\n  command = {dd_cmd}\nrule cc\n  command = {copy_cmd}\nbuild deps.dd: scan in.txt\nbuild out.txt: cc in.txt || deps.dd\n  dyndep = deps.dd\ndefault out.txt\n"
        );

        let mut graph = parse_str(&manifest).expect("parse");
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r1 = run_build(&mut graph, &mut db, &opts).expect("initial dyndep build");
        assert_eq!(r1.failures, 0);
        assert_eq!(r1.edges_run, 2);

        // Editing the dynamically discovered extra.h must dirty out.txt on the next run.
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("extra.h"), b"h2").expect("edit extra.h");
        let mut graph2 = parse_str(&manifest).expect("reparse");
        let r2 = run_build(&mut graph2, &mut db, &opts).expect("incremental dyndep build");
        assert_eq!(r2.failures, 0);
        assert_eq!(r2.edges_run, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_writes_ninja_logs_into_builddir() {
        let dir = std::env::temp_dir().join(format!("jonin-e2e-builddir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let manifest =
            "builddir = state_out\nrule ok\n  command = echo ok > $out\nbuild out.txt: ok\ndefault out.txt\n";
        let mut graph = parse_str(manifest).expect("parse");
        assert_eq!(resolve_state_dir(&dir, &graph), dir.join("state_out"));
        let mut db = BuildDb::new();
        let opts = RunOptions {
            base_dir: dir.clone(),
            jobs: Some(1),
            quiet: true,
            watchman: WatchmanMode::Off,
            ..RunOptions::default()
        };

        let r = run_build(&mut graph, &mut db, &opts).expect("build with builddir");
        assert_eq!(r.failures, 0);
        assert_eq!(r.edges_run, 1);
        assert!(dir.join("state_out").join(".ninja_log").exists());
        assert!(!dir.join(".ninja_log").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
