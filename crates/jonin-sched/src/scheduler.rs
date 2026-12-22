use std::cmp::Reverse;
use std::collections::BinaryHeap;

use jonin_graph::{EdgeId, Graph, NodeId, PoolId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryPressure {
    #[default]
    Green,
    Yellow,
    Red,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Bucket {
    Light,
    #[default]
    Medium,
    Heavy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReadyEntry {
    weight: i64,
    order: Reverse<u32>,
    edge: EdgeId,
}

/// Pool-aware critical path scheduler backed by per-pool max heaps.
pub struct ReadyScheduler {
    pub pressure: MemoryPressure,
    pool_depths: Vec<u32>,
    pool_active: Vec<u32>,
    pool_ready: Vec<BinaryHeap<ReadyEntry>>,
    edge_bucket: Vec<Bucket>,
    active_heavy: usize,
    max_heavy_yellow: usize,
    in_degree: Vec<u32>,
    had_changed_input: Vec<bool>,
    is_dirty: Vec<bool>,
    passthrough: Vec<bool>,
    edge_weight: Vec<i64>,
    remaining_dirty: usize,
    total_active: usize,
}

impl ReadyScheduler {
    pub fn from_dirty_edges(graph: &Graph, dirty_edges: &[EdgeId], edge_weight: Vec<i64>) -> Self {
        let edge_count = graph.edge_count();
        let pool_count = graph.pool_count();

        let mut is_dirty = vec![false; edge_count];
        for &e in dirty_edges {
            is_dirty[e.0 as usize] = true;
        }

        let mut passthrough = vec![false; edge_count];
        let mut tracked = dirty_edges.to_vec();
        let mut next = 0;
        while let Some(&edge) = tracked.get(next) {
            next += 1;
            for &out_node in graph.edge_all_outputs(edge) {
                for &dep in graph.node_out_edges(out_node) {
                    let di = dep.0 as usize;
                    if graph.is_phony_edge(dep) && !is_dirty[di] {
                        is_dirty[di] = true;
                        passthrough[di] = true;
                        tracked.push(dep);
                    }
                }
            }
        }

        let mut in_degree = vec![0u32; edge_count];
        let mut deps = Vec::new();
        for &edge in &tracked {
            tracked_dependents(graph, edge, &is_dirty, &mut deps);
            for dep in &deps {
                in_degree[dep.0 as usize] += 1;
            }
        }

        let had_changed_input = vec![false; edge_count];
        let mut pool_ready = vec![BinaryHeap::new(); pool_count];

        for &edge in dirty_edges {
            if in_degree[edge.0 as usize] == 0 {
                let pool = graph.edge_pool[edge.0 as usize].0 as usize;
                pool_ready[pool].push(ReadyEntry {
                    weight: edge_weight[edge.0 as usize],
                    order: Reverse(edge.0),
                    edge,
                });
            }
        }

        let pool_depths = graph.pools.iter().map(|p| p.depth).collect();
        let pool_active = vec![0u32; pool_count];

        Self {
            pressure: MemoryPressure::Green,
            pool_depths,
            pool_active,
            pool_ready,
            edge_bucket: vec![Bucket::Light; edge_count],
            active_heavy: 0,
            max_heavy_yellow: 1,
            in_degree,
            had_changed_input,
            is_dirty,
            passthrough,
            edge_weight,
            remaining_dirty: dirty_edges.len(),
            total_active: 0,
        }
    }

    pub fn set_edge_buckets(&mut self, buckets: Vec<Bucket>, max_heavy_yellow: usize) {
        self.edge_bucket = buckets;
        self.max_heavy_yellow = max_heavy_yellow.max(1);
    }

    pub fn active_heavy_count(&self) -> usize {
        self.active_heavy
    }

    pub fn edge_weights(&self) -> &[i64] {
        &self.edge_weight
    }

    pub fn remaining(&self) -> usize {
        self.remaining_dirty
    }

    pub fn active_count(&self) -> usize {
        self.total_active
    }

    pub fn has_ready(&self) -> bool {
        if self.pressure == MemoryPressure::Red && self.total_active > 0 {
            return false;
        }
        let skip_heavy = self.pressure == MemoryPressure::Yellow
            && self.active_heavy >= self.max_heavy_yellow
            && self.total_active > 0;
        self.pool_ready.iter().enumerate().any(|(p, heap)| {
            if heap.is_empty()
                || (self.pool_depths[p] > 0 && self.pool_active[p] >= self.pool_depths[p])
            {
                return false;
            }
            if !skip_heavy {
                return true;
            }
            heap.iter()
                .any(|entry| self.edge_bucket[entry.edge.0 as usize] != Bucket::Heavy)
        })
    }

    /// Pop the highest weighted ready edge whose pool has capacity, respecting
    /// `MemoryPressure` bucketing when in `Yellow` or `Red`.
    pub fn pop_next(&mut self) -> Option<EdgeId> {
        if self.pressure == MemoryPressure::Red && self.total_active > 0 {
            return None;
        }
        let skip_heavy = self.pressure == MemoryPressure::Yellow
            && self.active_heavy >= self.max_heavy_yellow
            && self.total_active > 0;

        if skip_heavy {
            let mut best_pool: Option<(usize, ReadyEntry)> = None;
            for (p, heap) in self.pool_ready.iter().enumerate() {
                let depth = self.pool_depths[p];
                if depth > 0 && self.pool_active[p] >= depth {
                    continue;
                }
                if let Some(&top) = heap
                    .iter()
                    .filter(|e| self.edge_bucket[e.edge.0 as usize] != Bucket::Heavy)
                    .max()
                {
                    if best_pool.is_none_or(|(_, cur)| top > cur) {
                        best_pool = Some((p, top));
                    }
                }
            }
            let (pool_idx, target) = best_pool?;
            let mut deferred = Vec::new();
            let mut popped = None;
            while let Some(entry) = self.pool_ready[pool_idx].pop() {
                if entry == target {
                    popped = Some(entry);
                    break;
                }
                deferred.push(entry);
            }
            for entry in deferred {
                self.pool_ready[pool_idx].push(entry);
            }
            let entry = popped?;
            self.pool_active[pool_idx] += 1;
            self.total_active += 1;
            return Some(entry.edge);
        }

        let mut best_pool: Option<(usize, ReadyEntry)> = None;
        for (p, heap) in self.pool_ready.iter().enumerate() {
            let depth = self.pool_depths[p];
            if depth > 0 && self.pool_active[p] >= depth {
                continue;
            }
            if let Some(&top) = heap.peek() {
                let better = match best_pool {
                    None => true,
                    Some((_, cur)) => top > cur,
                };
                if better {
                    best_pool = Some((p, top));
                }
            }
        }

        let (pool_idx, _) = best_pool?;
        let entry = self.pool_ready[pool_idx].pop()?;
        self.pool_active[pool_idx] += 1;
        self.total_active += 1;
        if self.edge_bucket[entry.edge.0 as usize] == Bucket::Heavy {
            self.active_heavy += 1;
        }
        Some(entry.edge)
    }

    pub fn add_inputs(&mut self, graph: &Graph, edge: EdgeId, old_inputs: &[NodeId]) {
        let ei = edge.0 as usize;
        if !self.is_dirty[ei] {
            return;
        }
        let old_producers: Vec<EdgeId> = old_inputs
            .iter()
            .filter_map(|&node| graph.node_in_edge(node))
            .collect();
        let mut new_producers: Vec<EdgeId> = graph
            .edge_all_inputs(edge)
            .iter()
            .filter_map(|&node| graph.node_in_edge(node))
            .filter(|producer| {
                *producer != edge
                    && self.is_dirty[producer.0 as usize]
                    && !old_producers.contains(producer)
            })
            .collect();
        new_producers.sort_unstable();
        new_producers.dedup();
        self.in_degree[ei] += new_producers.len() as u32;
    }

    fn release_active(&mut self, graph: &Graph, edge: EdgeId) {
        let pool_idx = graph.edge_pool[edge.0 as usize].0 as usize;
        debug_assert!(self.pool_active[pool_idx] > 0);
        self.pool_active[pool_idx] -= 1;
        self.total_active -= 1;
        if self.edge_bucket[edge.0 as usize] == Bucket::Heavy {
            self.active_heavy = self.active_heavy.saturating_sub(1);
        }
        self.remaining_dirty = self.remaining_dirty.saturating_sub(1);
        self.is_dirty[edge.0 as usize] = false;
    }

    /// Mark `edge` finished, release its pool slot, and enqueue newly unblocked dependents.
    pub fn mark_finished(&mut self, graph: &Graph, edge: EdgeId) {
        self.release_active(graph, edge);
        self.release_dependents(graph, edge, true, |_| false);
    }

    /// Mark a `restat = 1` edge finished whose outputs did not change, pruning any
    /// unblocked dependents that have no other changed inputs and satisfy `is_clean`.
    pub fn mark_finished_unchanged<F>(&mut self, graph: &Graph, edge: EdgeId, is_clean: F) -> usize
    where
        F: FnMut(EdgeId) -> bool,
    {
        self.release_active(graph, edge);
        self.release_dependents(graph, edge, false, is_clean)
    }

    fn release_dependents<F>(
        &mut self,
        graph: &Graph,
        edge: EdgeId,
        changed: bool,
        mut is_clean: F,
    ) -> usize
    where
        F: FnMut(EdgeId) -> bool,
    {
        let mut pruned = 0usize;
        let mut queue = vec![(edge, changed)];
        let mut deps = Vec::new();
        while let Some((cur, changed)) = queue.pop() {
            tracked_dependents(graph, cur, &self.is_dirty, &mut deps);
            for &dep in &deps {
                let di = dep.0 as usize;
                if changed {
                    self.had_changed_input[di] = true;
                }
                debug_assert!(self.in_degree[di] > 0);
                self.in_degree[di] -= 1;
                if self.in_degree[di] > 0 {
                    continue;
                }
                if self.passthrough[di] {
                    self.is_dirty[di] = false;
                    queue.push((dep, self.had_changed_input[di]));
                } else if !self.had_changed_input[di] && is_clean(dep) {
                    self.is_dirty[di] = false;
                    self.remaining_dirty = self.remaining_dirty.saturating_sub(1);
                    pruned += 1;
                    queue.push((dep, false));
                } else {
                    let dep_pool = graph.edge_pool[di].0 as usize;
                    self.pool_ready[dep_pool].push(ReadyEntry {
                        weight: self.edge_weight[di],
                        order: Reverse(dep.0),
                        edge: dep,
                    });
                }
            }
        }
        pruned
    }

    /// Mark `edge` failed, release its pool slot, and prune transitive dirty dependents.
    pub fn mark_failed(&mut self, graph: &Graph, edge: EdgeId) {
        self.release_active(graph, edge);

        let mut stack = vec![edge];
        let mut deps = Vec::new();
        while let Some(cur) = stack.pop() {
            tracked_dependents(graph, cur, &self.is_dirty, &mut deps);
            for &dep in &deps {
                let di = dep.0 as usize;
                self.is_dirty[di] = false;
                if !self.passthrough[di] {
                    self.remaining_dirty = self.remaining_dirty.saturating_sub(1);
                }
                stack.push(dep);
            }
        }
    }

    pub fn pool_active(&self, pool: PoolId) -> u32 {
        self.pool_active[pool.0 as usize]
    }
}

fn tracked_dependents(graph: &Graph, edge: EdgeId, is_dirty: &[bool], out: &mut Vec<EdgeId>) {
    out.clear();
    for &out_node in graph.edge_all_outputs(edge) {
        out.extend(
            graph
                .node_out_edges(out_node)
                .iter()
                .filter(|dep| is_dirty[dep.0 as usize]),
        );
    }
    out.sort_unstable();
    out.dedup();
}

#[cfg(test)]
mod tests {
    use jonin_graph::{
        edge_flags, BindingRange, EdgeSpec, GraphBuilder, PathStyle, RuleId, ScopeId,
    };

    use super::*;

    #[test]
    fn scheduler_orders_by_weight_and_respects_pool_depth() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let r = b
            .add_rule(String::from("r"), BindingRange::EMPTY)
            .expect("rule");
        let link_pool = b.add_pool(String::from("link"), 1).expect("pool");

        let mut edges = Vec::new();
        for (i, pool) in [(0, PoolId::DEFAULT), (1, link_pool), (2, link_pool)] {
            let out = b.intern_node(&format!("out{i}"));
            let e = b
                .add_edge(EdgeSpec {
                    rule: r,
                    scope: ScopeId::ROOT,
                    pool,
                    flags: 0,
                    bindings: BindingRange::EMPTY,
                    explicit_inputs: &[],
                    implicit_inputs: &[],
                    order_only_inputs: &[],
                    explicit_outputs: &[out],
                    implicit_outputs: &[],
                    validations: &[],
                })
                .expect("edge");
            edges.push(e);
        }
        let graph = b.finish();
        let mut sched = ReadyScheduler::from_dirty_edges(&graph, &edges, vec![4, 64, 16]);
        assert_eq!(sched.pop_next(), Some(EdgeId(1)));
        // Edge 2 is in link_pool (depth 1, occupied), so edge 0 runs next.
        assert_eq!(sched.pop_next(), Some(EdgeId(0)));
        assert_eq!(sched.pop_next(), None);

        sched.mark_finished(&graph, EdgeId(1));
        assert_eq!(sched.pop_next(), Some(EdgeId(2)));
        sched.mark_finished(&graph, EdgeId(0));
        sched.mark_finished(&graph, EdgeId(2));
        assert_eq!(sched.remaining(), 0);
        assert_eq!(sched.active_count(), 0);
    }

    #[test]
    fn scheduler_unblocks_dependent_once_through_shared_phony() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let r = b
            .add_rule(String::from("r"), BindingRange::EMPTY)
            .expect("rule");
        let o1 = b.intern_node("o1");
        let o2 = b.intern_node("o2");
        let alias = b.intern_node("alias");
        let top = b.intern_node("top");
        let mut add = |rule, inputs: &[_], outputs: &[_]| {
            b.add_edge(EdgeSpec {
                rule,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: if rule == RuleId::PHONY {
                    edge_flags::PHONY
                } else {
                    0
                },
                bindings: BindingRange::EMPTY,
                explicit_inputs: inputs,
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: outputs,
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("edge")
        };
        let generate = add(r, &[], &[o1, o2]);
        add(RuleId::PHONY, &[o1, o2], &[alias]);
        let consume = add(r, &[alias, o1], &[top]);
        let graph = b.finish();

        let mut sched = ReadyScheduler::from_dirty_edges(
            &graph,
            &[generate, consume],
            vec![0; graph.edge_count()],
        );
        assert_eq!(sched.pop_next(), Some(generate));
        assert_eq!(sched.pop_next(), None);
        sched.mark_finished(&graph, generate);
        assert_eq!(sched.pop_next(), Some(consume));
        sched.mark_finished(&graph, consume);
        assert_eq!(sched.remaining(), 0);
    }

    fn phony_chain_graph() -> (Graph, EdgeId, EdgeId, EdgeId) {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let r = b
            .add_rule(String::from("r"), BindingRange::EMPTY)
            .expect("rule");
        let generated = b.intern_node("generated");
        let alias1 = b.intern_node("alias1");
        let alias2 = b.intern_node("alias2");
        let top = b.intern_node("top");
        let other = b.intern_node("other");
        let mut add = |rule, inputs: &[_], outputs: &[_]| {
            b.add_edge(EdgeSpec {
                rule,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: if rule == RuleId::PHONY {
                    edge_flags::PHONY
                } else {
                    0
                },
                bindings: BindingRange::EMPTY,
                explicit_inputs: inputs,
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: outputs,
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("edge")
        };
        let generate = add(r, &[], &[generated]);
        add(RuleId::PHONY, &[generated], &[alias1]);
        add(RuleId::PHONY, &[alias1], &[alias2]);
        let consume = add(r, &[alias2], &[top]);
        let direct = add(r, &[generated], &[other]);
        (b.finish(), generate, consume, direct)
    }

    #[test]
    fn scheduler_prunes_through_phony_chain_when_output_is_unchanged() {
        let (graph, generate, consume, direct) = phony_chain_graph();
        let mut sched = ReadyScheduler::from_dirty_edges(
            &graph,
            &[generate, consume, direct],
            vec![0; graph.edge_count()],
        );
        assert_eq!(sched.pop_next(), Some(generate));
        assert_eq!(sched.pop_next(), None);
        assert_eq!(
            sched.mark_finished_unchanged(&graph, generate, |edge| edge == consume),
            1
        );
        assert_eq!(sched.pop_next(), Some(direct));
        assert_eq!(sched.pop_next(), None);
        sched.mark_finished(&graph, direct);
        assert_eq!(sched.remaining(), 0);
    }

    #[test]
    fn scheduler_drops_dependents_behind_phony_chain_on_failure() {
        let (graph, generate, consume, direct) = phony_chain_graph();
        let mut sched = ReadyScheduler::from_dirty_edges(
            &graph,
            &[generate, consume, direct],
            vec![0; graph.edge_count()],
        );
        assert_eq!(sched.pop_next(), Some(generate));
        sched.mark_failed(&graph, generate);
        assert_eq!(sched.pop_next(), None);
        assert_eq!(sched.remaining(), 0);
        assert_eq!(sched.active_count(), 0);
    }

    #[test]
    fn scheduler_red_pressure_pauses_dispatch_when_active() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let a = b.intern_node("a");
        let c = b.intern_node("c");
        let e0 = b
            .add_edge(EdgeSpec {
                rule: RuleId::PHONY,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[a],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("e0");
        let e1 = b
            .add_edge(EdgeSpec {
                rule: RuleId::PHONY,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[c],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("e1");
        let graph = b.finish();
        let mut sched =
            ReadyScheduler::from_dirty_edges(&graph, &[e0, e1], vec![0; graph.edge_count()]);
        sched.pressure = MemoryPressure::Red;
        // Never deadlocks when 0 jobs are active, then pauses until active drops back to 0.
        assert_eq!(sched.pop_next(), Some(e0));
        assert_eq!(sched.pop_next(), None);
        sched.pressure = MemoryPressure::Green;
        assert_eq!(sched.pop_next(), Some(e1));
    }

    #[test]
    fn scheduler_yellow_pressure_caps_heavy_and_runs_light() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let r = b
            .add_rule(String::from("r"), BindingRange::EMPTY)
            .expect("rule");
        let mut edges = Vec::new();
        for i in 0..3 {
            let out = b.intern_node(&format!("out{i}"));
            let e = b
                .add_edge(EdgeSpec {
                    rule: r,
                    scope: ScopeId::ROOT,
                    pool: PoolId::DEFAULT,
                    flags: 0,
                    bindings: BindingRange::EMPTY,
                    explicit_inputs: &[],
                    implicit_inputs: &[],
                    order_only_inputs: &[],
                    explicit_outputs: &[out],
                    implicit_outputs: &[],
                    validations: &[],
                })
                .expect("edge");
            edges.push(e);
        }
        let graph = b.finish();
        let mut sched = ReadyScheduler::from_dirty_edges(&graph, &edges, vec![64, 64, 1]);
        sched.set_edge_buckets(vec![Bucket::Heavy, Bucket::Heavy, Bucket::Light], 1);
        sched.pressure = MemoryPressure::Yellow;

        assert_eq!(sched.pop_next(), Some(EdgeId(0)));
        assert_eq!(sched.active_heavy_count(), 1);
        // Second heavy edge is capped in Yellow, so light edge 2 runs instead.
        assert_eq!(sched.pop_next(), Some(EdgeId(2)));
        assert_eq!(sched.pop_next(), None);

        sched.mark_finished(&graph, EdgeId(0));
        assert_eq!(sched.active_heavy_count(), 0);
        assert_eq!(sched.pop_next(), Some(EdgeId(1)));
    }
}
