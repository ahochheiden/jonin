use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use jonin_core::{
    compute_critical_path_weights, edge_flags, query_watchman, stat_path, to_cached,
    unix_nanos_to_ninja_mtime, BuildDb, EdgeId, EdgeWeighting, Graph, LogLoadStatus, NinjaDepsLog,
    NinjaLog, NodeId, ScopeId, WatchmanMode,
};

pub struct ToolContext<'a> {
    pub base_dir: &'a Path,
    pub db_path: &'a Path,
    pub dry_run: bool,
    pub verbose: bool,
    pub seed_edge_weights: Option<&'a Path>,
    pub watchman_mode: WatchmanMode,
}

impl ToolContext<'_> {
    fn state_dir(&self) -> &Path {
        self.db_path.parent().unwrap_or(self.base_dir)
    }
}

const TOOL_LIST: &[(&str, &str)] = &[
    ("clean", "clean built files"),
    (
        "cleandead",
        "clean built files that are no longer produced by the manifest",
    ),
    (
        "commands",
        "list all commands required to rebuild given targets",
    ),
    ("compdb", "dump JSON compilation database to stdout"),
    (
        "compdb-targets",
        "dump JSON compilation database for given targets to stdout",
    ),
    ("critpath", "print critical path chain and tier weights"),
    ("deps", "show dependencies stored in the deps log"),
    ("graph", "output graphviz dot file for targets"),
    (
        "inputs",
        "list all inputs required to rebuild given targets",
    ),
    ("list", "list available subtools"),
    (
        "missingdeps",
        "check deps log dependencies on generated files",
    ),
    ("query", "show inputs/outputs for a path"),
    ("recompact", "recompacts ninja internal data structures"),
    ("restat", "restats all outputs in the build log"),
    ("rules", "list all rules"),
    ("targets", "list targets by their rule or depth in the DAG"),
    ("trace", "emit Chrome trace JSON from .ninja_log"),
    ("watchman", "show Watchman root, clock, and delta status"),
];

pub fn print_tool_list() {
    println!("jonin subtools:");
    for &(name, desc) in TOOL_LIST {
        println!("    {name:<16} {desc}");
    }
}

pub fn run_tool(
    graph: &mut Graph,
    db: &mut BuildDb,
    ctx: &ToolContext<'_>,
    tool: &str,
    args: &[String],
) -> ExitCode {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let res = dispatch_tool(graph, db, ctx, tool, args, &mut out);
    if let Err(err) = res.and_then(|()| out.flush()) {
        eprintln!("jonin: error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

pub fn dispatch_tool(
    graph: &mut Graph,
    db: &mut BuildDb,
    ctx: &ToolContext<'_>,
    tool: &str,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    match tool {
        "rules" => tool_rules(graph, args, out),
        "targets" => tool_targets(graph, args, out),
        "clean" => tool_clean(graph, ctx, args, out),
        "cleandead" => tool_cleandead(graph, db, ctx, out),
        "compdb" => tool_compdb(graph, ctx.base_dir, args, out),
        "compdb-targets" => tool_compdb_targets(graph, ctx.base_dir, args, out),
        "deps" => tool_deps(graph, ctx.state_dir(), args, out),
        "recompact" => tool_recompact(graph, ctx.state_dir(), out),
        "restat" => tool_restat(db, ctx, args, out),
        "inputs" => tool_inputs(graph, db, args, out),
        "commands" => tool_commands(graph, args, out),
        "query" => tool_query(graph, args, out),
        "graph" => tool_graph(graph, args, out),
        "missingdeps" => tool_missingdeps(graph, ctx.state_dir(), out),
        "critpath" => tool_critpath(graph, db, ctx, args, out),
        "trace" => tool_trace(ctx.state_dir(), args, out),
        "watchman" => tool_watchman(graph, db, ctx, out),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown tool '{other}'"),
        )),
    }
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
                        .expand_in_scope(span, ScopeId::ROOT, &mut scratch);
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

fn tool_clean(
    graph: &Graph,
    ctx: &ToolContext<'_>,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut clean_generators = false;
    let mut by_rule = false;
    let mut targets: Vec<&str> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-g" => clean_generators = true,
            "-r" => by_rule = true,
            other => targets.push(other),
        }
    }

    let edges: Vec<EdgeId> = if by_rule {
        let wanted: HashSet<&str> = targets.iter().copied().collect();
        (0..graph.edge_count())
            .filter_map(|e| {
                let name = graph.rules[graph.edge_rule[e].0 as usize].name.as_str();
                wanted.contains(name).then_some(EdgeId(e as u32))
            })
            .collect()
    } else if targets.is_empty() {
        (0..graph.edge_count()).map(|e| EdgeId(e as u32)).collect()
    } else {
        collect_edges_for_targets(graph, &targets)?
    };

    let mut removed = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    let mut rsp_scratch = String::new();
    let mut dep_scratch = String::new();

    for edge in edges {
        let ei = edge.0 as usize;
        if graph.is_phony_edge(edge) {
            continue;
        }
        if !clean_generators && (graph.edge_flags[ei] & edge_flags::GENERATOR != 0) {
            continue;
        }

        for &nid in graph.edge_all_outputs(edge) {
            let rel = graph.node_path(nid);
            if seen.insert(rel.to_owned()) && remove_if_exists(ctx, rel, out)? {
                removed += 1;
            }
        }
        if graph.expand_edge_var(edge, "rspfile", &mut rsp_scratch)
            && !rsp_scratch.is_empty()
            && seen.insert(rsp_scratch.clone())
            && remove_if_exists(ctx, &rsp_scratch, out)?
        {
            removed += 1;
        }
        if graph.expand_edge_var(edge, "depfile", &mut dep_scratch)
            && !dep_scratch.is_empty()
            && seen.insert(dep_scratch.clone())
            && remove_if_exists(ctx, &dep_scratch, out)?
        {
            removed += 1;
        }
    }

    writeln!(out, "Cleaning... {removed} files.")
}

fn tool_cleandead(
    graph: &Graph,
    db: &mut BuildDb,
    ctx: &ToolContext<'_>,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut live_outputs: HashSet<&str> = HashSet::new();
    for e in 0..graph.edge_count() {
        let eid = EdgeId(e as u32);
        if graph.is_phony_edge(eid) {
            continue;
        }
        for &nid in graph.edge_all_outputs(eid) {
            live_outputs.insert(graph.node_path(nid));
        }
    }

    let mut candidates: BTreeSet<String> = BTreeSet::new();
    let log_path = ctx.state_dir().join(".ninja_log");
    if let Ok((log, LogLoadStatus::Loaded)) = NinjaLog::load(&log_path, false) {
        for path in log.entries.keys() {
            if !live_outputs.contains(path.as_str()) {
                candidates.insert(path.clone());
            }
        }
    }
    let deps_path = ctx.state_dir().join(".ninja_deps");
    if let Ok(Some(Ok(deps))) = NinjaDepsLog::load_file(&deps_path) {
        for &out_id in deps.deps_by_out.keys() {
            let path = &deps.paths[out_id as usize];
            if !live_outputs.contains(path.as_str()) {
                candidates.insert(path.clone());
            }
        }
    }
    for path in db.iter_record_paths() {
        if !live_outputs.contains(path) {
            candidates.insert(path.to_owned());
        }
    }

    let mut removed = 0usize;
    for path in &candidates {
        if remove_if_exists(ctx, path, out)? {
            removed += 1;
        }
        if !ctx.dry_run {
            db.remove_record(path);
            db.remove_file_state(path);
        }
    }
    if !ctx.dry_run && !candidates.is_empty() {
        let _ = db.write_file(ctx.db_path);
    }

    writeln!(out, "Cleaning... {removed} files.")
}

fn remove_if_exists(ctx: &ToolContext<'_>, rel: &str, out: &mut impl Write) -> io::Result<bool> {
    let full = resolve_path(ctx.base_dir, rel);
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.is_dir() {
        return Ok(false);
    }
    if ctx.verbose || ctx.dry_run {
        writeln!(out, "Remove {rel}")?;
    }
    if !ctx.dry_run {
        fs::remove_file(&full)?;
    }
    Ok(true)
}

fn tool_compdb(
    graph: &Graph,
    base_dir: &Path,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut expand_rsp = false;
    let mut rule_filter: HashSet<&str> = HashSet::new();
    for arg in args {
        if arg == "-x" {
            expand_rsp = true;
        } else {
            rule_filter.insert(arg.as_str());
        }
    }
    let edges: Vec<EdgeId> = (0..graph.edge_count())
        .filter_map(|e| {
            let eid = EdgeId(e as u32);
            if graph.is_phony_edge(eid) {
                return None;
            }
            if !rule_filter.is_empty() {
                let name = graph.rules[graph.edge_rule[e].0 as usize].name.as_str();
                if !rule_filter.contains(name) {
                    return None;
                }
            }
            Some(eid)
        })
        .collect();
    write_compdb_json(graph, base_dir, &edges, expand_rsp, out)
}

fn tool_compdb_targets(
    graph: &Graph,
    base_dir: &Path,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut expand_rsp = false;
    let mut targets: Vec<&str> = Vec::new();
    for arg in args {
        if arg == "-x" {
            expand_rsp = true;
        } else {
            targets.push(arg.as_str());
        }
    }
    let edges = collect_edges_for_targets(graph, &targets)?;
    write_compdb_json(graph, base_dir, &edges, expand_rsp, out)
}

fn write_compdb_json(
    graph: &Graph,
    base_dir: &Path,
    edges: &[EdgeId],
    expand_rsp: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let dir_str = base_dir.to_string_lossy();
    let mut cmd = String::new();
    let mut rsp_path = String::new();
    let mut rsp_content = String::new();

    writeln!(out, "[")?;
    let mut first = true;
    for &edge in edges {
        if graph.is_phony_edge(edge) {
            continue;
        }
        let ei = edge.0 as usize;
        let explicit_in = graph.edge_io[ei].explicit_in as usize;
        let Some(&first_in) = graph
            .edge_all_inputs(edge)
            .first()
            .filter(|_| explicit_in > 0)
        else {
            continue;
        };
        let Some(&first_out) = graph.edge_all_outputs(edge).first() else {
            continue;
        };

        graph.expand_edge_var(edge, "command", &mut cmd);
        if expand_rsp
            && graph.expand_edge_var(edge, "rspfile", &mut rsp_path)
            && !rsp_path.is_empty()
        {
            graph.expand_edge_var(edge, "rspfile_content", &mut rsp_content);
            let needle = format!("@{rsp_path}");
            if cmd.contains(&needle) {
                cmd = cmd.replace(&needle, &rsp_content);
            }
        }

        if !first {
            writeln!(out, ",")?;
        }
        first = false;
        write!(out, "  {{\n    \"directory\": ")?;
        write_json_string(out, &dir_str)?;
        write!(out, ",\n    \"command\": ")?;
        write_json_string(out, &cmd)?;
        write!(out, ",\n    \"file\": ")?;
        write_json_string(out, graph.node_path(first_in))?;
        write!(out, ",\n    \"output\": ")?;
        write_json_string(out, graph.node_path(first_out))?;
        write!(out, "\n  }}")?;
    }
    if !first {
        writeln!(out)?;
    }
    writeln!(out, "]")
}

fn write_json_string(out: &mut impl Write, s: &str) -> io::Result<()> {
    out.write_all(b"\"")?;
    for ch in s.chars() {
        match ch {
            '"' => out.write_all(b"\\\"")?,
            '\\' => out.write_all(b"\\\\")?,
            '\n' => out.write_all(b"\\n")?,
            '\r' => out.write_all(b"\\r")?,
            '\t' => out.write_all(b"\\t")?,
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32)?,
            c => write!(out, "{c}")?,
        }
    }
    out.write_all(b"\"")
}

fn tool_deps(
    graph: &Graph,
    base_dir: &Path,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let deps_path = base_dir.join(".ninja_deps");
    let deps_log = match NinjaDepsLog::load_file(&deps_path)? {
        Some(Ok(log)) => log,
        Some(Err(err)) => return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string())),
        None => return Ok(()),
    };

    if args.is_empty() {
        let mut outs: Vec<&str> = deps_log
            .deps_by_out
            .keys()
            .map(|&id| deps_log.paths[id as usize].as_str())
            .collect();
        outs.sort_unstable();
        for target in outs {
            print_dep_record(&deps_log, target, base_dir, out)?;
        }
        return Ok(());
    }

    for target in args {
        if graph.find_node(target).is_none() && deps_log.deps_for_output(target).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown target '{target}'"),
            ));
        }
        print_dep_record(&deps_log, target, base_dir, out)?;
    }
    Ok(())
}

fn print_dep_record(
    deps_log: &NinjaDepsLog,
    target: &str,
    base_dir: &Path,
    out: &mut impl Write,
) -> io::Result<()> {
    let Some((mtime, deps)) = deps_log.deps_for_output(target) else {
        writeln!(out, "{target}: deps not found")?;
        return Ok(());
    };
    let live_mtime = stat_path(&resolve_path(base_dir, target))
        .ok()
        .filter(|st| st.exists)
        .map_or(0, |st| unix_nanos_to_ninja_mtime(st.mtime_nanos));
    let status = if live_mtime == 0 || mtime < live_mtime {
        "STALE"
    } else {
        "VALID"
    };
    writeln!(
        out,
        "{target}: #deps {}, deps mtime {mtime} ({status})",
        deps.len()
    )?;
    for dep in deps {
        writeln!(out, "    {dep}")?;
    }
    writeln!(out)
}

fn tool_recompact(graph: &Graph, base_dir: &Path, out: &mut impl Write) -> io::Result<()> {
    let mut live_outputs: HashSet<&str> = HashSet::new();
    for e in 0..graph.edge_count() {
        let eid = EdgeId(e as u32);
        for &nid in graph.edge_all_outputs(eid) {
            live_outputs.insert(graph.node_path(nid));
        }
    }

    let deps_path = base_dir.join(".ninja_deps");
    if let Some(Ok(deps)) = NinjaDepsLog::load_file(&deps_path)? {
        let mut compacted = NinjaDepsLog::new();
        for (&out_id, rec) in &deps.deps_by_out {
            let out_name = &deps.paths[out_id as usize];
            if live_outputs.contains(out_name.as_str()) {
                let dep_names: Vec<&str> = rec
                    .deps
                    .iter()
                    .map(|&id| deps.paths[id as usize].as_str())
                    .collect();
                compacted.record_deps(out_name, rec.mtime, &dep_names);
            }
        }
        compacted.write_file(&deps_path)?;
        writeln!(
            out,
            "recompacting deps: {} -> {} records",
            deps.deps_by_out.len(),
            compacted.deps_by_out.len()
        )?;
    }

    let log_path = base_dir.join(".ninja_log");
    if let Ok((mut log, LogLoadStatus::Loaded)) = NinjaLog::load(&log_path, false) {
        let before = log.entries.len();
        log.entries.retain(|k, _| live_outputs.contains(k.as_str()));
        log.write_all_v7(&log_path)?;
        writeln!(
            out,
            "recompacting log: {before} -> {} entries",
            log.entries.len()
        )?;
    }
    Ok(())
}

fn tool_restat(
    db: &mut BuildDb,
    ctx: &ToolContext<'_>,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let log_path = ctx.state_dir().join(".ninja_log");
    let (mut log, status) = NinjaLog::load(&log_path, false)?;
    let filter: HashSet<&str> = args.iter().map(String::as_str).collect();
    let mut updated = 0usize;

    if status == LogLoadStatus::Loaded {
        for (path, entry) in &mut log.entries {
            if !filter.is_empty() && !filter.contains(path.as_str()) {
                continue;
            }
            if let Ok(st) = stat_path(&resolve_path(ctx.base_dir, path)) {
                if st.exists {
                    entry.mtime = unix_nanos_to_ninja_mtime(st.mtime_nanos);
                    db.set_file_state(path, to_cached(st));
                    if let Some(rec) = db.get_record_mut(path) {
                        rec.output_mtime_nanos = st.mtime_nanos;
                    }
                    updated += 1;
                }
            }
        }
        if !ctx.dry_run {
            log.write_all_v7(&log_path)?;
            let _ = db.write_file(ctx.db_path);
        }
    }

    writeln!(out, "restatted {updated} outputs.")
}

fn tool_inputs(
    graph: &Graph,
    db: &BuildDb,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut include_deps = false;
    let mut targets: Vec<&str> = Vec::new();
    for arg in args {
        if arg == "-d" {
            include_deps = true;
        } else {
            targets.push(arg.as_str());
        }
    }

    let edges = collect_edges_for_targets(graph, &targets)?;
    let mut inputs: BTreeSet<&str> = BTreeSet::new();
    for edge in edges {
        for &nid in graph.edge_all_inputs(edge) {
            inputs.insert(graph.node_path(nid));
        }
        if include_deps {
            for &out_nid in graph.edge_all_outputs(edge) {
                if let Some(rec) = db.get_record(graph.node_path(out_nid)) {
                    for dep in db.record_deps(rec) {
                        inputs.insert(dep);
                    }
                }
            }
        }
    }

    for path in inputs {
        writeln!(out, "{path}")?;
    }
    Ok(())
}

fn tool_commands(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let mut single = false;
    let mut targets: Vec<&str> = Vec::new();
    for arg in args {
        if arg == "-s" {
            single = true;
        } else {
            targets.push(arg.as_str());
        }
    }

    let edges = collect_edges_for_targets(graph, &targets)?;
    let mut cmd = String::new();
    if single {
        if let Some(&last) = edges.iter().rev().find(|&&e| !graph.is_phony_edge(e)) {
            graph.expand_edge_var(last, "command", &mut cmd);
            writeln!(out, "{cmd}")?;
        }
        return Ok(());
    }

    for edge in edges {
        if graph.is_phony_edge(edge) {
            continue;
        }
        graph.expand_edge_var(edge, "command", &mut cmd);
        writeln!(out, "{cmd}")?;
    }
    Ok(())
}

fn tool_query(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    if args.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a target to query",
        ));
    }

    for target in args {
        let Some(nid) = graph.find_node(target) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown target '{target}'"),
            ));
        };
        writeln!(out, "{target}:")?;
        if let Some(edge) = graph.node_in_edge(nid) {
            let ei = edge.0 as usize;
            let rule_name = &graph.rules[graph.edge_rule[ei].0 as usize].name;
            writeln!(out, "  input: {rule_name}")?;
            let io_counts = graph.edge_io[ei];
            let all_in = graph.edge_all_inputs(edge);
            let exp_end = io_counts.explicit_in as usize;
            let imp_end = exp_end + io_counts.implicit_in as usize;
            for (idx, &in_node) in all_in.iter().enumerate() {
                let prefix = if idx < exp_end {
                    ""
                } else if idx < imp_end {
                    "|"
                } else {
                    "||"
                };
                writeln!(out, "    {prefix}{}", graph.node_path(in_node))?;
            }
            for &val_node in graph.edge_validations(edge) {
                writeln!(out, "    |@{}", graph.node_path(val_node))?;
            }
        }
        writeln!(out, "  outputs:")?;
        for &out_edge in graph.node_out_edges(nid) {
            for &out_node in graph.edge_all_outputs(out_edge) {
                writeln!(out, "    {}", graph.node_path(out_node))?;
            }
        }
    }
    Ok(())
}

fn tool_graph(graph: &Graph, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let targets: Vec<&str> = args.iter().map(String::as_str).collect();
    let edges = collect_edges_for_targets(graph, &targets)?;

    writeln!(out, "digraph ninja {{")?;
    writeln!(out, "rankdir=\"LR\"")?;
    writeln!(out, "node [fontsize=10, shape=box, height=0.25]")?;
    writeln!(out, "edge [fontsize=10]")?;

    let mut emitted_nodes: HashSet<NodeId> = HashSet::new();
    for edge in edges {
        let ei = edge.0 as usize;
        let rule_name = &graph.rules[graph.edge_rule[ei].0 as usize].name;
        let outputs = graph.edge_all_outputs(edge);
        let inputs = graph.edge_all_inputs(edge);

        for &n in outputs.iter().chain(inputs.iter()) {
            if emitted_nodes.insert(n) {
                write!(out, "\"n{}\" [label=", n.0)?;
                write_json_string(out, graph.node_path(n))?;
                writeln!(out, "]")?;
            }
        }

        if outputs.len() == 1 && inputs.len() == 1 {
            write!(out, "\"n{}\" -> \"n{}\" [label=", inputs[0].0, outputs[0].0)?;
            write_json_string(out, rule_name)?;
            writeln!(out, "]")?;
        } else {
            write!(out, "\"e{}\" [label=", edge.0)?;
            write_json_string(out, rule_name)?;
            writeln!(out, ", shape=ellipse]")?;
            for &o in outputs {
                writeln!(out, "\"e{}\" -> \"n{}\"", edge.0, o.0)?;
            }
            for &i in inputs {
                writeln!(out, "\"n{}\" -> \"e{}\"", i.0, edge.0)?;
            }
        }
    }

    writeln!(out, "}}")
}

fn tool_missingdeps(graph: &Graph, base_dir: &Path, out: &mut impl Write) -> io::Result<()> {
    let deps_path = base_dir.join(".ninja_deps");
    let Some(Ok(deps_log)) = NinjaDepsLog::load_file(&deps_path)? else {
        writeln!(out, "Processed 0 nodes.")?;
        return Ok(());
    };

    let mut missing_count = 0usize;
    let mut processed = 0usize;

    for e in 0..graph.edge_count() {
        let eid = EdgeId(e as u32);
        let Some(&primary_out) = graph.edge_all_outputs(eid).first() else {
            continue;
        };
        let out_name = graph.node_path(primary_out);
        let Some((_, deps)) = deps_log.deps_for_output(out_name) else {
            continue;
        };
        processed += 1;

        let reachable = collect_ancestor_nodes(graph, eid);
        for dep in deps {
            let Some(dep_node) = graph.find_node(dep) else {
                continue;
            };
            if graph.node_in_edge(dep_node).is_some() && !reachable.contains(&dep_node) {
                writeln!(
                    out,
                    "Missing dep: {out_name} uses {dep} (generated by rule '{}')",
                    graph.rules[graph.edge_rule
                        [graph.node_in_edge(dep_node).expect("in edge").0 as usize]
                        .0 as usize]
                        .name
                )?;
                missing_count += 1;
            }
        }
    }

    writeln!(
        out,
        "Processed {processed} nodes. Found {missing_count} missing dependencies."
    )
}

fn collect_ancestor_nodes(graph: &Graph, edge: EdgeId) -> HashSet<NodeId> {
    let mut visited_edges: HashSet<EdgeId> = HashSet::new();
    let mut nodes: HashSet<NodeId> = HashSet::new();
    let mut stack = vec![edge];
    while let Some(cur) = stack.pop() {
        if !visited_edges.insert(cur) {
            continue;
        }
        for &n in graph.edge_all_inputs(cur) {
            nodes.insert(n);
            if let Some(prod) = graph.node_in_edge(n) {
                stack.push(prod);
            }
        }
    }
    nodes
}

fn tool_critpath(
    graph: &mut Graph,
    db: &BuildDb,
    ctx: &ToolContext<'_>,
    args: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut limit = 20usize;
    let mut targets: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-n" && i + 1 < args.len() {
            limit = args[i + 1].parse::<usize>().unwrap_or(20);
            i += 2;
        } else {
            targets.push(args[i].as_str());
            i += 1;
        }
    }

    let seed_path = ctx.seed_edge_weights.map(PathBuf::from).or_else(|| {
        graph
            .lookup_top_level_var("seed_edge_weights")
            .filter(|s| !s.is_empty())
            .map(|s| resolve_path(ctx.base_dir, s))
    });
    let seed_log = seed_path
        .as_deref()
        .and_then(|p| NinjaLog::load(p, false).ok())
        .filter(|(_, st)| *st == LogLoadStatus::Loaded)
        .map(|(l, _)| l);

    let topo = collect_edges_for_targets(graph, &targets)?;
    let mut durations: HashMap<EdgeId, i64> = HashMap::with_capacity(topo.len());
    compute_critical_path_weights(graph, &topo, EdgeWeighting::Tiers, |g, edge| {
        let mut ms = -1i64;
        for &out_nid in g.edge_all_outputs(edge) {
            let p = g.node_path(out_nid);
            if let Some(rec) = db.get_record(p) {
                if rec.duration_ms > 0 {
                    ms = i64::from(rec.duration_ms);
                    break;
                }
            }
            if let Some(entry) = seed_log.as_ref().and_then(|s| s.lookup(p)) {
                ms = i64::from(entry.elapsed_ms());
                break;
            }
        }
        durations.insert(edge, ms);
        ms
    });

    let Some(mut cur) = topo
        .iter()
        .copied()
        .filter(|&e| !graph.is_phony_edge(e))
        .max_by_key(|&e| graph.edge_weight[e.0 as usize])
    else {
        writeln!(out, "critical path: (empty)")?;
        return Ok(());
    };

    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    while seen.insert(cur) && chain.len() < limit {
        chain.push(cur);
        let mut best_next: Option<EdgeId> = None;
        for &out_nid in graph.edge_all_outputs(cur) {
            for &dep_edge in graph.node_out_edges(out_nid) {
                if !durations.contains_key(&dep_edge) {
                    continue;
                }
                if best_next.is_none_or(|b| {
                    graph.edge_weight[dep_edge.0 as usize] > graph.edge_weight[b.0 as usize]
                }) {
                    best_next = Some(dep_edge);
                }
            }
        }
        let Some(next) = best_next else {
            break;
        };
        cur = next;
    }

    let total_ms: i64 = chain
        .iter()
        .map(|e| durations.get(e).copied().unwrap_or(0).max(0))
        .sum();
    writeln!(
        out,
        "critical path ({} edges, top weight {}, recorded duration {} ms):",
        chain.len(),
        graph.edge_weight[chain[0].0 as usize],
        total_ms
    )?;
    for (idx, &edge) in chain.iter().enumerate() {
        let weight = graph.edge_weight[edge.0 as usize];
        let ms = durations.get(&edge).copied().unwrap_or(-1);
        let label = graph
            .edge_all_outputs(edge)
            .first()
            .map_or("<no-output>", |&n| graph.node_path(n));
        writeln!(
            out,
            "  {:>2}. weight={:<4} dur={:>6}ms  {label}",
            idx + 1,
            weight,
            ms
        )?;
    }
    Ok(())
}

fn tool_trace(base_dir: &Path, args: &[String], out: &mut impl Write) -> io::Result<()> {
    let log_path = base_dir.join(".ninja_log");
    let (log, status) = NinjaLog::load(&log_path, false)?;
    if status != LogLoadStatus::Loaded {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no readable .ninja_log at {}", log_path.display()),
        ));
    }

    let mut entries: Vec<&jonin_core::NinjaLogEntry> = log.entries.values().collect();
    entries.sort_by_key(|e| (e.start_ms, e.end_ms));

    let mut lanes: Vec<u32> = Vec::new();
    let mut buf = Vec::new();
    writeln!(buf, "[")?;
    for (idx, entry) in entries.iter().enumerate() {
        let tid = if let Some(slot) = lanes.iter().position(|&end| end <= entry.start_ms) {
            lanes[slot] = entry.end_ms;
            slot + 1
        } else {
            lanes.push(entry.end_ms);
            lanes.len()
        };
        if idx > 0 {
            writeln!(buf, ",")?;
        }
        write!(buf, "  {{\"name\": ")?;
        write_json_string(&mut buf, &entry.output)?;
        write!(
            buf,
            ", \"cat\": \"targets\", \"ph\": \"X\", \"ts\": {}, \"dur\": {}, \"pid\": 1, \"tid\": {tid}}}",
            u64::from(entry.start_ms) * 1000,
            u64::from(entry.elapsed_ms()) * 1000,
        )?;
    }
    if !entries.is_empty() {
        writeln!(buf)?;
    }
    writeln!(buf, "]")?;

    if let Some(dest) = args.first() {
        fs::write(resolve_path(base_dir, dest), &buf)?;
        writeln!(out, "wrote {} trace events to {dest}", entries.len())
    } else {
        out.write_all(&buf)
    }
}

fn tool_watchman(
    graph: &Graph,
    db: &BuildDb,
    ctx: &ToolContext<'_>,
    out: &mut impl Write,
) -> io::Result<()> {
    writeln!(
        out,
        "saved watchman root:  {}",
        db.watchman_root.as_deref().unwrap_or("<none>")
    )?;
    writeln!(
        out,
        "saved watchman clock: {}",
        db.watchman_clock.as_deref().unwrap_or("<none>")
    )?;
    writeln!(out, "cached file states:   {}", db.file_state_count())?;
    writeln!(out, "cached build records: {}", db.record_count())?;

    match query_watchman(
        ctx.base_dir,
        db.watchman_root.as_deref(),
        db.watchman_clock.as_deref(),
        graph.path_style,
        ctx.watchman_mode,
    ) {
        Ok(Some(delta)) => {
            writeln!(out, "live watchman root:   {}", delta.root)?;
            writeln!(out, "live watchman clock:  {}", delta.clock)?;
            writeln!(out, "fresh instance:       {}", delta.is_fresh_instance)?;
            writeln!(out, "changed paths:        {}", delta.changed_paths.len())?;
        }
        Ok(None) => {
            writeln!(out, "live watchman:        unavailable or disabled")?;
        }
        Err(err) => {
            writeln!(out, "live watchman error:  {err}")?;
        }
    }
    Ok(())
}

fn collect_edges_for_targets(graph: &Graph, targets: &[&str]) -> io::Result<Vec<EdgeId>> {
    let roots: Vec<NodeId> = if !targets.is_empty() {
        let mut nodes = Vec::with_capacity(targets.len());
        for &t in targets {
            let Some(nid) = graph.find_node(t) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unknown target '{t}'"),
                ));
            };
            nodes.push(nid);
        }
        nodes
    } else if !graph.defaults.is_empty() {
        graph.defaults.clone()
    } else {
        (0..graph.node_count())
            .filter_map(|n| {
                let nid = NodeId(n as u32);
                (graph.node_in_edge(nid).is_some() && graph.node_out_edges(nid).is_empty())
                    .then_some(nid)
            })
            .collect()
    };

    let mut visited = vec![false; graph.edge_count()];
    let mut order = Vec::new();
    let mut stack: Vec<(EdgeId, usize)> = Vec::new();

    for root in roots {
        let Some(edge) = graph.node_in_edge(root) else {
            continue;
        };
        if visited[edge.0 as usize] {
            continue;
        }
        visited[edge.0 as usize] = true;
        stack.push((edge, 0));

        while let Some((cur, idx)) = stack.last_mut() {
            let cur_edge = *cur;
            let inputs = graph.edge_all_inputs(cur_edge);
            if *idx < inputs.len() {
                let in_node = inputs[*idx];
                *idx += 1;
                if let Some(prod) = graph.node_in_edge(in_node) {
                    if !visited[prod.0 as usize] {
                        visited[prod.0 as usize] = true;
                        stack.push((prod, 0));
                    }
                }
            } else {
                order.push(cur_edge);
                stack.pop();
            }
        }
    }

    Ok(order)
}

fn resolve_path(base_dir: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

#[cfg(test)]
mod tests {
    use jonin_core::{parse_str, BuildRecord, NinjaLogEntry};

    use super::*;

    fn sample_manifest() -> &'static str {
        "rule cc\n  command = clang -c $in -o $out\n  description = CC $out\n  deps = gcc\nrule link\n  command = clang $in -o $out\nrule gen\n  command = gen $out\n  generator = 1\nbuild gen.h: gen\nbuild a.o: cc a.c | gen.h\nbuild b.o: cc b.c\nbuild app: link a.o b.o\ndefault app\n"
    }

    fn run_str(
        graph: &mut Graph,
        db: &mut BuildDb,
        ctx: &ToolContext<'_>,
        tool: &str,
        args: &[&str],
    ) -> io::Result<String> {
        let mut buf = Vec::new();
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        dispatch_tool(graph, db, ctx, tool, &owned, &mut buf)?;
        Ok(String::from_utf8(buf).expect("UTF-8 output"))
    }

    #[test]
    fn tool_list_is_sorted() {
        assert!(TOOL_LIST.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn tools_query_inputs_commands_compdb_graph_and_unknown() {
        let dir = std::env::temp_dir().join(format!("jonin-tools-basic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let db_path = dir.join(".jonin_db");
        let mut graph = parse_str(sample_manifest()).expect("parse");
        let mut db = BuildDb::new();
        let ctx = ToolContext {
            base_dir: &dir,
            db_path: &db_path,
            dry_run: false,
            verbose: false,
            seed_edge_weights: None,
            watchman_mode: WatchmanMode::Off,
        };

        let query = run_str(&mut graph, &mut db, &ctx, "query", &["a.o"]).expect("query");
        assert!(query.contains("input: cc"));
        assert!(query.contains("    a.c"));
        assert!(query.contains("    |gen.h"));
        assert!(query.contains("    app"));

        let inputs = run_str(&mut graph, &mut db, &ctx, "inputs", &["app"]).expect("inputs");
        assert_eq!(inputs, "a.c\na.o\nb.c\nb.o\ngen.h\n");

        let cmds = run_str(&mut graph, &mut db, &ctx, "commands", &["-s", "app"]).expect("cmds");
        assert_eq!(cmds, "clang a.o b.o -o app\n");

        let compdb = run_str(&mut graph, &mut db, &ctx, "compdb", &["cc"]).expect("compdb");
        assert!(compdb.contains("\"command\": \"clang -c a.c -o a.o\""));
        assert!(compdb.contains("\"output\": \"b.o\""));
        assert!(!compdb.contains("\"output\": \"app\""));

        let compdb_t =
            run_str(&mut graph, &mut db, &ctx, "compdb-targets", &["a.o"]).expect("compdb-t");
        assert!(compdb_t.contains("\"output\": \"a.o\""));
        assert!(!compdb_t.contains("\"output\": \"b.o\""));

        let dot = run_str(&mut graph, &mut db, &ctx, "graph", &["a.o"]).expect("graph");
        assert!(dot.starts_with("digraph ninja {"));
        assert!(dot.contains("label=\"cc\""));

        let err = run_str(&mut graph, &mut db, &ctx, "bogus", &[]).expect_err("unknown tool");
        assert!(err.to_string().contains("unknown tool 'bogus'"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tools_clean_cleandead_deps_missingdeps_recompact_restat_critpath_trace() {
        let dir = std::env::temp_dir().join(format!("jonin-tools-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("gen.h"), b"h").expect("gen.h");
        fs::write(dir.join("a.o"), b"obj").expect("a.o");
        fs::write(dir.join("b.o"), b"obj").expect("b.o");
        fs::write(dir.join("dead.o"), b"old").expect("dead.o");

        let mut log = NinjaLog::new();
        log.record(NinjaLogEntry {
            start_ms: 0,
            end_ms: 1500,
            mtime: 10,
            output: String::from("a.o"),
            command_hash: 1,
        });
        log.record(NinjaLogEntry {
            start_ms: 0,
            end_ms: 25,
            mtime: 10,
            output: String::from("dead.o"),
            command_hash: 2,
        });
        log.write_all_v7(&dir.join(".ninja_log"))
            .expect("write log");

        let mut deps = NinjaDepsLog::new();
        deps.record_deps("b.o", 10, &["b.c", "gen.h"]);
        deps.record_deps("dead.o", 10, &["dead.c"]);
        deps.write_file(&dir.join(".ninja_deps"))
            .expect("write deps");

        let db_path = dir.join(".jonin_db");
        let mut graph = parse_str(sample_manifest()).expect("parse");
        let mut db = BuildDb::new();
        db.insert_record(
            "a.o",
            BuildRecord {
                duration_ms: 1500,
                ..BuildRecord::default()
            },
        );
        let ctx = ToolContext {
            base_dir: &dir,
            db_path: &db_path,
            dry_run: false,
            verbose: false,
            seed_edge_weights: None,
            watchman_mode: WatchmanMode::Off,
        };

        let deps_out = run_str(&mut graph, &mut db, &ctx, "deps", &["b.o"]).expect("deps");
        assert!(deps_out.contains("b.o: #deps 2"));
        assert!(deps_out.contains("    gen.h"));

        let missing = run_str(&mut graph, &mut db, &ctx, "missingdeps", &[]).expect("missingdeps");
        assert!(missing.contains("Missing dep: b.o uses gen.h"));
        assert!(missing.contains("Found 1 missing dependencies."));

        let crit = run_str(&mut graph, &mut db, &ctx, "critpath", &[]).expect("critpath");
        assert!(crit.contains("a.o"));
        assert!(crit.contains("app"));

        let trace = run_str(&mut graph, &mut db, &ctx, "trace", &[]).expect("trace");
        assert!(trace.contains("\"name\": \"a.o\""));
        assert!(trace.contains("\"dur\": 1500000"));

        let wm = run_str(&mut graph, &mut db, &ctx, "watchman", &[]).expect("watchman");
        assert!(wm.contains("unavailable or disabled"));

        let restat = run_str(&mut graph, &mut db, &ctx, "restat", &["a.o"]).expect("restat");
        assert!(restat.contains("restatted 1 outputs."));

        let cleandead = run_str(&mut graph, &mut db, &ctx, "cleandead", &[]).expect("cleandead");
        assert!(cleandead.contains("1 files"));
        assert!(!dir.join("dead.o").exists());
        assert!(dir.join("a.o").exists());

        let recomp = run_str(&mut graph, &mut db, &ctx, "recompact", &[]).expect("recompact");
        assert!(recomp.contains("2 -> 1"));

        let clean = run_str(&mut graph, &mut db, &ctx, "clean", &[]).expect("clean");
        assert!(clean.contains("2 files"));
        assert!(!dir.join("a.o").exists());
        assert!(!dir.join("b.o").exists());
        assert!(dir.join("gen.h").exists());

        let clean_g = run_str(&mut graph, &mut db, &ctx, "clean", &["-g"]).expect("clean -g");
        assert!(clean_g.contains("1 files"));
        assert!(!dir.join("gen.h").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
