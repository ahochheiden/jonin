use std::fmt;

use jonin_fs::HashFs;
use jonin_graph::{edge_flags, EdgeId, Graph, NodeId};
use jonin_state::{
    compute_build_hash, ninja_command_hash, BuildDb, BuildHash, BuildRecord, DbPathId,
};
use rayon::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    UnknownTarget(String),
    MissingInput { path: String, needed_by: String },
    DependencyCycle(String),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTarget(t) => write!(f, "unknown target '{t}'"),
            Self::MissingInput { path, needed_by } => {
                write!(
                    f,
                    "'{path}', needed by '{needed_by}', missing and no known rule to make it"
                )
            }
            Self::DependencyCycle(path) => write!(f, "dependency cycle: {path}"),
        }
    }
}

impl std::error::Error for PlanError {}

#[derive(Debug, Clone)]
pub struct DirtyReason {
    pub edge: EdgeId,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct BuildPlan {
    pub wanted_edges: Vec<EdgeId>,
    pub dirty_edges: Vec<EdgeId>,
    pub explanations: Vec<DirtyReason>,
}

/// Resolve requested targets (or defaults/roots), detect cycles, and return edges in topological order.
pub fn collect_wanted_subgraph(
    graph: &Graph,
    requested_targets: &[String],
) -> Result<Vec<EdgeId>, PlanError> {
    let target_nodes = resolve_targets(graph, requested_targets)?;
    collect_wanted_edges(graph, &target_nodes)
}

/// Collect the deduplicated graph nodes and discovered DB dep path IDs referenced by `wanted_edges`.
pub fn collect_sync_scope(
    graph: &Graph,
    fs: &HashFs,
    db: &BuildDb,
    wanted_edges: &[EdgeId],
) -> (Vec<NodeId>, Vec<DbPathId>) {
    let mut node_seen = vec![false; graph.node_count()];
    let mut dep_seen = vec![false; db.path_count()];
    let mut wanted_nodes = Vec::new();
    let mut wanted_db_paths = Vec::new();

    for &edge in wanted_edges {
        for &nid in graph.edge_all_inputs(edge) {
            if !node_seen[nid.0 as usize] {
                node_seen[nid.0 as usize] = true;
                wanted_nodes.push(nid);
            }
        }
        let outputs = graph.edge_all_outputs(edge);
        for &nid in outputs {
            if !node_seen[nid.0 as usize] {
                node_seen[nid.0 as usize] = true;
                wanted_nodes.push(nid);
            }
        }
        if let Some(&primary) = outputs.first() {
            if let Some(rec) = node_record(graph, fs, db, primary) {
                for &dep_id in db.record_dep_ids(rec) {
                    let idx = dep_id as usize;
                    if idx < dep_seen.len() && !dep_seen[idx] {
                        dep_seen[idx] = true;
                        wanted_db_paths.push(dep_id);
                        if let Some(node) = fs.dep_node(dep_id) {
                            if !node_seen[node.0 as usize] {
                                node_seen[node.0 as usize] = true;
                                wanted_nodes.push(node);
                            }
                        }
                    }
                }
            }
        }
    }

    (wanted_nodes, wanted_db_paths)
}

/// Resolve requested targets (or defaults/roots), detect cycles, and compute dirty edges.
pub fn compute_plan(
    graph: &Graph,
    fs: &HashFs,
    db: &BuildDb,
    requested_targets: &[String],
    collect_explanations: bool,
) -> Result<BuildPlan, PlanError> {
    let topo_edges = collect_wanted_subgraph(graph, requested_targets)?;
    compute_plan_for_edges(graph, fs, db, topo_edges, collect_explanations)
}

/// Compute dirty edges for an already collected topological edge subgraph.
pub fn compute_plan_for_edges(
    graph: &Graph,
    fs: &HashFs,
    db: &BuildDb,
    topo_edges: Vec<EdgeId>,
    collect_explanations: bool,
) -> Result<BuildPlan, PlanError> {
    type SelfCheck = Result<(Option<String>, Vec<EdgeId>), PlanError>;
    let self_checks: Vec<SelfCheck> = topo_edges
        .par_iter()
        .map_init(String::new, |cmd_scratch, &edge| {
            let reason =
                edge_self_dirty_reason(graph, fs, db, edge, collect_explanations, cmd_scratch)?;
            let producers = if reason.is_none() {
                discovered_dep_producers(graph, fs, db, edge)
            } else {
                Vec::new()
            };
            Ok((reason, producers))
        })
        .collect();

    let mut is_dirty = vec![false; graph.edge_count()];
    let mut dirty_edges = Vec::new();
    let mut explanations = Vec::new();

    for (&edge, self_check) in topo_edges.iter().zip(self_checks) {
        let (self_reason, producers) = self_check?;
        let dirty_producer = || {
            producers
                .iter()
                .find(|producer| is_dirty[producer.0 as usize])
                .and_then(|&producer| graph.edge_all_outputs(producer).first().copied())
        };
        let reason = dirty_input(graph, edge, &is_dirty)
            .or_else(dirty_producer)
            .map(|input| {
                if collect_explanations {
                    let out = graph.edge_all_outputs(edge).first();
                    format!(
                        "output {}: input {} is dirty",
                        out.map_or("", |&nid| graph.node_path(nid)),
                        graph.node_path(input)
                    )
                } else {
                    String::new()
                }
            })
            .or(self_reason);
        if let Some(why) = reason {
            is_dirty[edge.0 as usize] = true;
            if !graph.is_phony_edge(edge) {
                check_order_only_inputs(graph, fs, edge)?;
                dirty_edges.push(edge);
            }
            if collect_explanations {
                explanations.push(DirtyReason { edge, reason: why });
            }
        }
    }

    Ok(BuildPlan {
        wanted_edges: topo_edges,
        dirty_edges,
        explanations,
    })
}

/// Check whether `edge` is clean with respect to its current disk/HashFS inputs and DB record
/// (ignoring upstream dirty flags, used for `restat = 1` pruning).
pub fn is_edge_self_clean(graph: &Graph, fs: &HashFs, db: &BuildDb, edge: EdgeId) -> bool {
    let mut cmd_scratch = String::new();
    matches!(
        edge_self_dirty_reason(graph, fs, db, edge, false, &mut cmd_scratch),
        Ok(None)
    )
}

fn dirty_input(graph: &Graph, edge: EdgeId, is_dirty: &[bool]) -> Option<NodeId> {
    let ei = edge.0 as usize;
    let count = (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
    graph.edge_all_inputs(edge)[..count]
        .iter()
        .copied()
        .find(|&node| {
            graph
                .node_in_edge(node)
                .is_some_and(|in_edge| is_dirty[in_edge.0 as usize])
        })
}

pub(crate) fn node_record<'a>(
    graph: &Graph,
    fs: &HashFs,
    db: &'a BuildDb,
    node: NodeId,
) -> Option<&'a BuildRecord> {
    db.get_record_by_id(fs.node_db_path(graph, db, node)?)
}

fn discovered_dep_producers(graph: &Graph, fs: &HashFs, db: &BuildDb, edge: EdgeId) -> Vec<EdgeId> {
    let Some(rec) = graph
        .edge_all_outputs(edge)
        .first()
        .and_then(|&primary| node_record(graph, fs, db, primary))
    else {
        return Vec::new();
    };
    let mut producers = Vec::new();
    let mut pending = Vec::new();
    let mut seen_phony = Vec::new();
    for node in db
        .record_dep_ids(rec)
        .iter()
        .filter_map(|&dep_id| fs.dep_node(dep_id))
    {
        pending.extend(graph.node_in_edge(node));
        while let Some(producer) = pending.pop() {
            if graph.is_phony_edge(producer) {
                if seen_phony.contains(&producer) {
                    continue;
                }
                seen_phony.push(producer);
                let ei = producer.0 as usize;
                let count =
                    (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
                pending.extend(
                    graph.edge_all_inputs(producer)[..count]
                        .iter()
                        .filter_map(|&input| graph.node_in_edge(input)),
                );
            } else if producer != edge && producers.last() != Some(&producer) {
                producers.push(producer);
            }
        }
    }
    producers.sort_unstable();
    producers.dedup();
    producers
}

fn resolve_targets(graph: &Graph, requested: &[String]) -> Result<Vec<NodeId>, PlanError> {
    if !requested.is_empty() {
        let mut nodes = Vec::with_capacity(requested.len());
        for name in requested {
            let id = graph
                .find_node(name)
                .ok_or_else(|| PlanError::UnknownTarget(name.clone()))?;
            nodes.push(id);
        }
        return Ok(nodes);
    }

    if !graph.defaults.is_empty() {
        return Ok(graph.defaults.clone());
    }

    let mut roots = Vec::new();
    for n in 0..graph.node_count() {
        let nid = NodeId(n as u32);
        if graph.node_in_edge(nid).is_some() && graph.node_out_edges(nid).is_empty() {
            roots.push(nid);
        }
    }
    Ok(roots)
}

fn collect_wanted_edges(graph: &Graph, roots: &[NodeId]) -> Result<Vec<EdgeId>, PlanError> {
    const UNVISITED: u8 = 0;
    const VISITING: u8 = 1;
    const VISITED: u8 = 2;

    let mut state = vec![UNVISITED; graph.edge_count()];
    let mut order = Vec::new();
    let mut stack: Vec<(EdgeId, usize, bool)> = Vec::new();

    for &root in roots {
        let Some(edge) = graph.node_in_edge(root) else {
            continue;
        };
        if state[edge.0 as usize] != UNVISITED {
            continue;
        }
        state[edge.0 as usize] = VISITING;
        stack.push((edge, 0, false));

        while let Some((cur, idx, in_validations)) = stack.last_mut() {
            let cur_edge = *cur;
            let deps = if *in_validations {
                graph.edge_validations(cur_edge)
            } else {
                graph.edge_all_inputs(cur_edge)
            };

            if *idx < deps.len() {
                let dep_node = deps[*idx];
                *idx += 1;
                if let Some(dep_edge) = graph.node_in_edge(dep_node) {
                    match state[dep_edge.0 as usize] {
                        VISITED => {}
                        VISITING => {
                            return Err(PlanError::DependencyCycle(cycle_path(
                                graph, &stack, dep_edge, dep_node,
                            )));
                        }
                        _ => {
                            state[dep_edge.0 as usize] = VISITING;
                            stack.push((dep_edge, 0, false));
                        }
                    }
                }
            } else if !*in_validations && !graph.edge_validations(cur_edge).is_empty() {
                *in_validations = true;
                *idx = 0;
            } else {
                state[cur_edge.0 as usize] = VISITED;
                order.push(cur_edge);
                stack.pop();
            }
        }
    }

    Ok(order)
}

fn edge_self_dirty_reason(
    graph: &Graph,
    fs: &HashFs,
    db: &BuildDb,
    edge: EdgeId,
    explain: bool,
    cmd_scratch: &mut String,
) -> Result<Option<String>, PlanError> {
    let ei = edge.0 as usize;
    let is_phony = graph.edge_flags[ei] & edge_flags::PHONY != 0;
    let explicit_and_implicit_count =
        (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
    let all_inputs = graph.edge_all_inputs(edge);
    let non_order_inputs = &all_inputs[..explicit_and_implicit_count];
    let outputs = graph.edge_all_outputs(edge);
    let primary_out = outputs.first().map_or("", |&nid| graph.node_path(nid));

    let mut max_input_mtime = i64::MIN;
    let mut dirty_input_path: Option<&str> = None;

    for &in_node in non_order_inputs {
        if let Some(in_edge) = graph.node_in_edge(in_node) {
            if dirty_input_path.is_none() && is_always_dirty_phony(graph, fs, in_edge) {
                dirty_input_path = Some(graph.node_path(in_node));
            }
            if let Some(st) = fs.node_state(in_node) {
                if st.exists && st.mtime_nanos > max_input_mtime {
                    max_input_mtime = st.mtime_nanos;
                }
            }
        } else {
            let st = fs.node_state(in_node).unwrap_or_default();
            if !st.exists {
                if is_phony {
                    if dirty_input_path.is_none() {
                        dirty_input_path = Some(graph.node_path(in_node));
                    }
                } else {
                    return Err(PlanError::MissingInput {
                        path: graph.node_path(in_node).to_owned(),
                        needed_by: primary_out.to_owned(),
                    });
                }
            } else if st.mtime_nanos > max_input_mtime {
                max_input_mtime = st.mtime_nanos;
            }
        }
    }

    let alias_inputs = phony_alias_inputs(graph, fs, non_order_inputs);
    for &in_node in &alias_inputs {
        let st = fs.node_state(in_node).unwrap_or_default();
        if st.exists && st.mtime_nanos > max_input_mtime {
            max_input_mtime = st.mtime_nanos;
        }
    }

    if let Some(in_path) = dirty_input_path {
        return Ok(Some(if explain {
            format!("output {primary_out}: input {in_path} is dirty")
        } else {
            String::new()
        }));
    }

    if is_phony {
        let missing_output = outputs
            .iter()
            .any(|&out| !fs.node_state(out).unwrap_or_default().exists);
        if all_inputs.is_empty() && missing_output {
            return Ok(Some(if explain {
                format!("output {primary_out} of phony edge with no inputs doesn't exist")
            } else {
                String::new()
            }));
        }
        return Ok(None);
    }

    let mut min_output_mtime = i64::MAX;
    for &out_node in outputs {
        let st = fs.node_state(out_node).unwrap_or_default();
        if !st.exists {
            return Ok(Some(if explain {
                format!("output {} doesn't exist", graph.node_path(out_node))
            } else {
                String::new()
            }));
        }
        if st.mtime_nanos < min_output_mtime {
            min_output_mtime = st.mtime_nanos;
        }
    }

    let is_restat = graph.edge_flags[ei] & edge_flags::RESTAT != 0;
    let is_generator = graph.edge_flags[ei] & edge_flags::GENERATOR != 0;
    let mut effective_output_mtime = min_output_mtime;
    let requires_deps = graph.edge_flags[ei] & edge_flags::HAS_DEPS != 0;
    if let Some(rec) = outputs
        .first()
        .and_then(|&out| node_record(graph, fs, db, out))
    {
        if rec.hash != BuildHash(0) && !is_generator {
            expand_hash_command(graph, edge, cmd_scratch);
            let live_hash = compute_build_hash(
                cmd_scratch,
                outputs.iter().map(|&n| graph.node_path(n)),
                non_order_inputs
                    .iter()
                    .chain(&alias_inputs)
                    .chain(digested_outputs(fs, outputs))
                    .map(|&n| fs.node_fingerprint(graph, n)),
                db.record_dep_ids(rec)
                    .iter()
                    .map(|&dep_id| fs.db_path_fingerprint(graph, db, dep_id)),
            );
            if live_hash != rec.hash {
                return Ok(Some(if explain {
                    format!("output {primary_out}: build hash changed")
                } else {
                    String::new()
                }));
            }
            if !is_restat && max_input_mtime > min_output_mtime && !has_digest(fs, non_order_inputs)
            {
                return Ok(Some(if explain {
                    format!("output {primary_out} older than most recent input")
                } else {
                    String::new()
                }));
            }
            return Ok(None);
        }

        if rec.command_hash != 0 && !is_generator {
            expand_hash_command(graph, edge, cmd_scratch);
            if ninja_command_hash(cmd_scratch) != rec.command_hash {
                return Ok(Some(if explain {
                    format!("command line changed for {primary_out}")
                } else {
                    String::new()
                }));
            }
        }

        if is_restat && rec.output_mtime_nanos > 0 {
            effective_output_mtime = rec.output_mtime_nanos;
        }

        if requires_deps && rec.discovered_deps.is_empty() && rec.output_mtime_nanos == 0 {
            return Ok(Some(if explain {
                format!("deps for {primary_out} are missing")
            } else {
                String::new()
            }));
        }

        for &dep_id in db.record_dep_ids(rec) {
            let st = fs.dep_state(graph, db, dep_id);
            if !st.exists {
                let dep = db.path_str(dep_id);
                return Ok(Some(if explain {
                    format!("output {primary_out}: discovered dep {dep} is missing")
                } else {
                    String::new()
                }));
            }
            if st.mtime_nanos > max_input_mtime {
                max_input_mtime = st.mtime_nanos;
            }
        }
    } else if requires_deps {
        return Ok(Some(if explain {
            format!("deps for {primary_out} are missing")
        } else {
            String::new()
        }));
    } else if !is_generator {
        return Ok(Some(if explain {
            format!("command line not found in log for {primary_out}")
        } else {
            String::new()
        }));
    }

    if max_input_mtime > effective_output_mtime {
        return Ok(Some(if explain {
            format!("output {primary_out}: input is newer than output")
        } else {
            String::new()
        }));
    }

    Ok(None)
}

/// Expand the command of `edge` the way Ninja hashes it: the command line followed by the
/// response file content, so a change to either one dirties the edge.
pub(crate) fn expand_hash_command(graph: &Graph, edge: EdgeId, out: &mut String) {
    graph.expand_edge_var(edge, "command", out);
    let mut content = String::new();
    if graph.expand_edge_var(edge, "rspfile_content", &mut content) && !content.is_empty() {
        out.push_str(";rspfile=");
        out.push_str(&content);
    }
}

fn is_always_dirty_phony(graph: &Graph, fs: &HashFs, edge: EdgeId) -> bool {
    if !graph.is_phony_edge(edge) {
        return false;
    }
    let missing = |node: &NodeId| !fs.node_state(*node).is_some_and(|st| st.exists);
    let mut pending = vec![edge];
    let mut seen = Vec::new();
    while let Some(cur) = pending.pop() {
        if !graph.is_phony_edge(cur) || seen.contains(&cur) {
            continue;
        }
        seen.push(cur);
        let inputs = graph.edge_all_inputs(cur);
        if inputs.is_empty() && graph.edge_all_outputs(cur).iter().any(missing) {
            return true;
        }
        let ei = cur.0 as usize;
        let count = (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
        for node in &inputs[..count] {
            match graph.node_in_edge(*node) {
                Some(in_edge) => pending.push(in_edge),
                None if missing(node) => return true,
                None => {}
            }
        }
    }
    false
}

fn alias_edge(graph: &Graph, fs: &HashFs, node: NodeId) -> Option<EdgeId> {
    let edge = graph.node_in_edge(node)?;
    let is_file = fs.node_state(node).is_some_and(|st| st.exists);
    (graph.is_phony_edge(edge) && !is_file).then_some(edge)
}

/// Inputs reached through phony edges whose output is not a file. Ninja gives such an output
/// the mtime of its newest input, so a change behind an alias dirties the edges that use it.
pub(crate) fn phony_alias_inputs(graph: &Graph, fs: &HashFs, inputs: &[NodeId]) -> Vec<NodeId> {
    let mut pending: Vec<EdgeId> = inputs
        .iter()
        .filter_map(|&node| alias_edge(graph, fs, node))
        .collect();
    let mut seen = Vec::new();
    let mut found = Vec::new();
    while let Some(edge) = pending.pop() {
        if seen.contains(&edge) {
            continue;
        }
        seen.push(edge);
        let ei = edge.0 as usize;
        let count = (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
        for &node in &graph.edge_all_inputs(edge)[..count] {
            match alias_edge(graph, fs, node) {
                Some(inner) => pending.push(inner),
                None => found.push(node),
            }
        }
    }
    found
}

/// Outputs that have a content digest. They go into the build hash after the inputs, so an
/// output whose content changed is rebuilt and one that was only touched is not.
pub(crate) fn digested_outputs<'a>(
    fs: &'a HashFs,
    outputs: &'a [NodeId],
) -> impl Iterator<Item = &'a NodeId> {
    outputs
        .iter()
        .filter(|&&node| fs.node_state(node).is_some_and(|st| st.digest.is_some()))
}

fn has_digest(fs: &HashFs, inputs: &[NodeId]) -> bool {
    inputs
        .iter()
        .any(|&node| fs.node_state(node).is_some_and(|st| st.digest.is_some()))
}

/// Ninja refuses to build an edge whose order only input is missing and has no rule.
fn check_order_only_inputs(graph: &Graph, fs: &HashFs, edge: EdgeId) -> Result<(), PlanError> {
    let ei = edge.0 as usize;
    let count = (graph.edge_io[ei].explicit_in + graph.edge_io[ei].implicit_in) as usize;
    for &node in &graph.edge_all_inputs(edge)[count..] {
        let exists = fs.node_state(node).is_some_and(|st| st.exists);
        if graph.node_in_edge(node).is_none() && !exists {
            let needed_by = graph.edge_all_outputs(edge).first();
            return Err(PlanError::MissingInput {
                path: graph.node_path(node).to_owned(),
                needed_by: needed_by
                    .map_or_else(String::new, |&out| graph.node_path(out).to_owned()),
            });
        }
    }
    Ok(())
}

fn cycle_path(
    graph: &Graph,
    stack: &[(EdgeId, usize, bool)],
    cycle_edge: EdgeId,
    cycle_node: NodeId,
) -> String {
    let start = stack
        .iter()
        .position(|&(edge, ..)| edge == cycle_edge)
        .unwrap_or(0);
    let mut path = graph.node_path(cycle_node).to_owned();
    for &(edge, next, in_validations) in &stack[start..] {
        let deps = if in_validations {
            graph.edge_validations(edge)
        } else {
            graph.edge_all_inputs(edge)
        };
        path.push_str(" -> ");
        path.push_str(graph.node_path(deps[next - 1]));
    }
    path
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread;
    use std::time::Duration;

    use jonin_fs::{to_cached, WatchmanMode};
    use jonin_parse::parse_str;
    use jonin_state::{compute_build_hash, file_fingerprint, BuildRecord};

    use super::*;

    #[test]
    fn plan_detects_clean_dirty_and_missing_input() {
        let dir = std::env::temp_dir().join(format!("jonin-plan-basic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");

        let manifest = "rule cc\n  command = cc -c $in -o $out\nbuild a.o: cc a.c\ndefault a.o\n";
        let graph = parse_str(manifest).expect("parse");
        let mut db = BuildDb::new();
        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), false);
        hfs.sync(&graph, &db, WatchmanMode::Off).expect("sync");

        let unrecorded = compute_plan(&graph, &hfs, &db, &[], true).expect("plan unrecorded");
        assert_eq!(unrecorded.dirty_edges, vec![EdgeId(0)]);
        assert!(unrecorded.explanations[0]
            .reason
            .contains("not found in log"));

        db.insert_record("a.o", BuildRecord::default());
        let plan = compute_plan(&graph, &hfs, &db, &[], true).expect("plan clean");
        assert_eq!(plan.dirty_edges, Vec::<EdgeId>::new());

        fs::remove_file(dir.join("a.o")).expect("remove a.o");
        let mut hfs2 = HashFs::new(dir.clone(), graph.node_count(), false);
        hfs2.sync(&graph, &db, WatchmanMode::Off).expect("sync 2");
        let plan2 = compute_plan(&graph, &hfs2, &db, &[], true).expect("plan missing out");
        assert_eq!(plan2.dirty_edges, vec![EdgeId(0)]);
        assert!(plan2.explanations[0].reason.contains("doesn't exist"));

        fs::remove_file(dir.join("a.c")).expect("remove a.c");
        let mut hfs3 = HashFs::new(dir.clone(), graph.node_count(), false);
        hfs3.sync(&graph, &db, WatchmanMode::Off).expect("sync 3");
        let err = compute_plan(&graph, &hfs3, &db, &[], false).expect_err("missing input");
        assert!(matches!(err, PlanError::MissingInput { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jonin-plan-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn plan_dir(
        dir: &std::path::Path,
        manifest: &str,
        db: &BuildDb,
    ) -> Result<BuildPlan, PlanError> {
        let graph = parse_str(manifest).expect("parse");
        let mut hfs = HashFs::new(dir.to_path_buf(), graph.node_count(), false);
        hfs.sync(&graph, db, WatchmanMode::Off).expect("sync");
        compute_plan(&graph, &hfs, db, &[], true)
    }

    fn hash_record(dir: &std::path::Path, manifest: &str, command: &str) -> BuildRecord {
        let graph = parse_str(manifest).expect("parse");
        let mut hfs = HashFs::new(dir.to_path_buf(), graph.node_count(), false);
        hfs.sync(&graph, &BuildDb::new(), WatchmanMode::Off)
            .expect("sync");
        let input = to_cached(
            hfs.node_state(graph.find_node("a.c").expect("a.c"))
                .expect("state"),
        );
        BuildRecord {
            hash: compute_build_hash(command, ["a.o"], [file_fingerprint("a.c", input)], []),
            ..BuildRecord::default()
        }
    }

    #[test]
    fn plan_phony_alias_tracks_inputs() {
        let dir = scratch_dir("alias");
        let manifest =
            "rule cc\n  command = cc $out\nbuild alias: phony a.c\nbuild a.o: cc alias\ndefault a.o\n";
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        let mut db = BuildDb::new();
        db.insert_record("a.o", BuildRecord::default());

        let clean = plan_dir(&dir, manifest, &db).expect("plan clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.c"), b"int b;").expect("edit a.c");
        let dirty = plan_dir(&dir, manifest, &db).expect("plan dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(1)]);
        assert!(dirty.explanations[0]
            .reason
            .contains("input is newer than output"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_phony_without_inputs_checks_output() {
        let dir = scratch_dir("phony-file");
        let manifest =
            "rule cc\n  command = cc $out\nbuild have.h: phony\nbuild a.o: cc have.h\ndefault a.o\n";
        fs::write(dir.join("have.h"), b"int a;").expect("write have.h");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        let mut db = BuildDb::new();
        db.insert_record("a.o", BuildRecord::default());

        let clean = plan_dir(&dir, manifest, &db).expect("plan clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        fs::remove_file(dir.join("have.h")).expect("remove have.h");
        let dirty = plan_dir(&dir, manifest, &db).expect("plan dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(1)]);
        assert!(dirty.explanations[0]
            .reason
            .contains("of phony edge with no inputs doesn't exist"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_missing_order_only_input() {
        let dir = scratch_dir("order-only");
        let manifest = "rule cc\n  command = cc $out\nbuild a.o: cc a.c || gone.h\ndefault a.o\n";
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        let mut db = BuildDb::new();

        let err = plan_dir(&dir, manifest, &db).expect_err("missing order only input");
        assert_eq!(
            err,
            PlanError::MissingInput {
                path: String::from("gone.h"),
                needed_by: String::from("a.o"),
            }
        );

        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        db.insert_record("a.o", BuildRecord::default());
        let clean = plan_dir(&dir, manifest, &db).expect("plan clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_output_older_than_input() {
        let dir = scratch_dir("older");
        let manifest = "rule cc\n  command = cc -c $in -o $out\nbuild a.o: cc a.c\n";
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        let mut db = BuildDb::new();
        db.insert_record("a.o", hash_record(&dir, manifest, "cc -c a.c -o a.o"));

        let dirty = plan_dir(&dir, manifest, &db).expect("plan dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);
        assert!(dirty.explanations[0]
            .reason
            .contains("older than most recent input"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_hashes_rspfile_content() {
        let dir = scratch_dir("rspfile");
        let rule = "rule r\n  command = r $out\n  rspfile = $out.rsp\n  rspfile_content = ";
        let one = format!("{rule}one\nbuild a.o: r a.c\n");
        let two = format!("{rule}two\nbuild a.o: r a.c\n");
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        let mut db = BuildDb::new();
        db.insert_record("a.o", hash_record(&dir, &one, "r a.o;rspfile=one"));

        let clean = plan_dir(&dir, &one, &db).expect("plan clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        let dirty = plan_dir(&dir, &two, &db).expect("plan dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);
        assert!(dirty.explanations[0].reason.contains("build hash changed"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_detects_command_change_in_migrated_log() {
        use jonin_state::{NinjaLog, NinjaLogEntry};

        let dir = scratch_dir("migrated");
        let manifest = "rule cc\n  command = cc -O2 $out\nbuild a.o: cc a.c\n";
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");
        let mut log = NinjaLog::new();
        log.record(NinjaLogEntry {
            start_ms: 0,
            end_ms: 10,
            mtime: 0,
            output: String::from("a.o"),
            command_hash: ninja_command_hash("cc -O2 a.o"),
        });
        let mut db = BuildDb::new();
        db.import_ninja_logs(&log, None);

        let clean = plan_dir(&dir, manifest, &db).expect("plan clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        let changed = manifest.replace("-O2", "-O3");
        let dirty = plan_dir(&dir, &changed, &db).expect("plan dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);
        assert!(dirty.explanations[0]
            .reason
            .contains("command line changed"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_uses_build_hash_for_command_change_and_detects_cycles() {
        let dir = std::env::temp_dir().join(format!("jonin-plan-hash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("a.c"), b"int a;").expect("write a.c");
        fs::write(dir.join("a.o"), b"obj").expect("write a.o");

        let manifest = "rule cc\n  command = cc -O2 -c $in -o $out\nbuild a.o: cc a.c\n";
        let graph = parse_str(manifest).expect("parse");
        let mut db = BuildDb::new();
        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), false);
        hfs.sync(&graph, &db, WatchmanMode::Off).expect("sync");

        let in_node = graph.find_node("a.c").expect("a.c");
        let in_state = to_cached(hfs.node_state(in_node).expect("state"));
        let hash = compute_build_hash(
            "cc -O2 -c a.c -o a.o",
            ["a.o"],
            [file_fingerprint("a.c", in_state)],
            [],
        );
        db.insert_record(
            "a.o",
            BuildRecord {
                hash,
                ..BuildRecord::default()
            },
        );

        let clean = compute_plan(&graph, &hfs, &db, &[], false).expect("clean hash");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        let changed_graph =
            parse_str("rule cc\n  command = cc -O3 -c $in -o $out\nbuild a.o: cc a.c\n")
                .expect("parse changed");
        let mut hfs2 = HashFs::new(dir.clone(), changed_graph.node_count(), false);
        hfs2.sync(&changed_graph, &db, WatchmanMode::Off)
            .expect("sync 2");
        let dirty = compute_plan(&changed_graph, &hfs2, &db, &[], true).expect("dirty hash");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);
        assert!(dirty.explanations[0].reason.contains("build hash changed"));

        let cyclic = parse_str("rule r\n  command = true\nbuild a: r b\nbuild b: r a\n")
            .expect("parse cycle");
        let hfs3 = HashFs::new(dir.clone(), cyclic.node_count(), false);
        let err = compute_plan(&cyclic, &hfs3, &db, &[String::from("a")], false)
            .expect_err("cycle error");
        assert_eq!(err.to_string(), "dependency cycle: a -> b -> a");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_respects_migrated_restat_mtime() {
        use jonin_state::{unix_nanos_to_ninja_mtime, NinjaLog, NinjaLogEntry};

        let dir = std::env::temp_dir().join(format!("jonin-plan-restat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("out.h"), b"header").expect("write out.h");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("in.h"), b"newer input").expect("write in.h");

        let manifest =
            "rule inst\n  command = cp $in $out\n  restat = 1\nbuild out.h: inst in.h\ndefault out.h\n";
        let graph = parse_str(manifest).expect("parse");

        let mut hfs = HashFs::new(dir.clone(), graph.node_count(), false);
        let empty_db = BuildDb::new();
        hfs.sync(&graph, &empty_db, WatchmanMode::Off)
            .expect("sync");
        let in_mtime = hfs
            .node_state(graph.find_node("in.h").expect("in.h"))
            .expect("in state")
            .mtime_nanos;

        // Migrated .ninja_log records restat mtime >= newest input -> clean even though
        // on disk out.h is older than in.h.
        let mut log = NinjaLog::new();
        log.record(NinjaLogEntry {
            start_ms: 0,
            end_ms: 10,
            mtime: unix_nanos_to_ninja_mtime(in_mtime + 1_000_000_000),
            output: String::from("out.h"),
            command_hash: ninja_command_hash("cp in.h out.h"),
        });
        let mut db = BuildDb::new();
        db.import_ninja_logs(&log, None);

        let clean = compute_plan(&graph, &hfs, &db, &[], true).expect("plan restat clean");
        assert_eq!(clean.dirty_edges, Vec::<EdgeId>::new());

        // If migrated restat mtime is older than input, edge must still be dirty.
        let mut stale_log = NinjaLog::new();
        stale_log.record(NinjaLogEntry {
            start_ms: 0,
            end_ms: 10,
            mtime: unix_nanos_to_ninja_mtime(in_mtime - 1_000_000_000),
            output: String::from("out.h"),
            command_hash: ninja_command_hash("cp in.h out.h"),
        });
        let mut stale_db = BuildDb::new();
        stale_db.import_ninja_logs(&stale_log, None);

        let dirty = compute_plan(&graph, &hfs, &stale_db, &[], true).expect("plan restat dirty");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_generator_ignores_command_change_and_missing_log() {
        let dir = std::env::temp_dir().join(format!("jonin-plan-gen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("in.txt"), b"cfg").expect("write in.txt");
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("build.ninja"), b"# gen").expect("write build.ninja");

        let manifest_v1 = "rule gen\n  command = gen --v1 $in $out\n  generator = 1\nbuild build.ninja: gen in.txt\ndefault build.ninja\n";
        let g1 = parse_str(manifest_v1).expect("parse v1");
        let mut db = BuildDb::new();
        let mut hfs = HashFs::new(dir.clone(), g1.node_count(), false);
        hfs.sync(&g1, &db, WatchmanMode::Off).expect("sync");

        // No DB record yet, output newer than input -> generator rule stays clean.
        let clean1 = compute_plan(&g1, &hfs, &db, &[], false).expect("clean no log");
        assert_eq!(clean1.dirty_edges, Vec::<EdgeId>::new());

        // Even with a BuildRecord for v1 command, changing command to v2 keeps generator clean.
        let in_st = to_cached(
            hfs.node_state(g1.find_node("in.txt").expect("in"))
                .expect("st"),
        );
        let h1 = compute_build_hash(
            "gen --v1 in.txt build.ninja",
            ["build.ninja"],
            [file_fingerprint("in.txt", in_st)],
            [],
        );
        db.insert_record(
            "build.ninja",
            BuildRecord {
                hash: h1,
                ..BuildRecord::default()
            },
        );
        let manifest_v2 = "rule gen\n  command = gen --v2 $in $out\n  generator = 1\nbuild build.ninja: gen in.txt\ndefault build.ninja\n";
        let g2 = parse_str(manifest_v2).expect("parse v2");
        let mut hfs2 = HashFs::new(dir.clone(), g2.node_count(), false);
        hfs2.sync(&g2, &db, WatchmanMode::Off).expect("sync 2");
        let clean2 = compute_plan(&g2, &hfs2, &db, &[], false).expect("clean cmd change");
        assert_eq!(clean2.dirty_edges, Vec::<EdgeId>::new());

        // Touching input newer than output marks generator dirty.
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.join("in.txt"), b"cfg2").expect("edit in.txt");
        let mut hfs3 = HashFs::new(dir.clone(), g2.node_count(), false);
        hfs3.sync(&g2, &db, WatchmanMode::Off).expect("sync 3");
        let dirty = compute_plan(&g2, &hfs3, &db, &[], false).expect("dirty input");
        assert_eq!(dirty.dirty_edges, vec![EdgeId(0)]);

        let _ = fs::remove_dir_all(&dir);
    }
}
