use jonin_graph::{EdgeId, Graph};

pub const TIER_PHONY: i64 = 0;
pub const TIER_SHORT: i64 = 1;
pub const TIER_MEDIUM: i64 = 4;
pub const TIER_HEAVY: i64 = 16;
pub const TIER_MASSIVE: i64 = 64;

pub const SHORT_CUTOFF_MS: i64 = 1_000;
pub const MEDIUM_CUTOFF_MS: i64 = 10_000;
pub const HEAVY_CUTOFF_MS: i64 = 60_000;

/// Four tier logarithmic edge weight heuristic matching `ahochheiden/ninja`.
pub fn edge_weight_heuristic(is_phony: bool, prev_elapsed_ms: i64) -> i64 {
    if is_phony {
        return TIER_PHONY;
    }
    if prev_elapsed_ms < SHORT_CUTOFF_MS {
        TIER_SHORT
    } else if prev_elapsed_ms < MEDIUM_CUTOFF_MS {
        TIER_MEDIUM
    } else if prev_elapsed_ms < HEAVY_CUTOFF_MS {
        TIER_HEAVY
    } else {
        TIER_MASSIVE
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EdgeWeighting {
    #[default]
    Tiers,
    Duration,
}

impl EdgeWeighting {
    pub fn self_weight(self, is_phony: bool, prev_elapsed_ms: i64) -> i64 {
        match self {
            Self::Tiers => edge_weight_heuristic(is_phony, prev_elapsed_ms),
            Self::Duration if is_phony => 0,
            Self::Duration => prev_elapsed_ms.max(1),
        }
    }
}

/// Compute bottom up critical path weights for `wanted_edges` (given in topological order:
/// dependencies before dependents) and store them in `graph.edge_weight`.
pub fn compute_critical_path_weights<F>(
    graph: &mut Graph,
    wanted_edges: &[EdgeId],
    weighting: EdgeWeighting,
    mut prev_elapsed_ms: F,
) where
    F: FnMut(&Graph, EdgeId) -> i64,
{
    for &edge in wanted_edges.iter().rev() {
        let ei = edge.0 as usize;
        let self_weight =
            weighting.self_weight(graph.is_phony_edge(edge), prev_elapsed_ms(graph, edge));
        let mut max_downstream = 0i64;
        for &out_node in graph.edge_all_outputs(edge) {
            for &dependent in graph.node_out_edges(out_node) {
                let w = graph.edge_weight[dependent.0 as usize];
                if w > max_downstream {
                    max_downstream = w;
                }
            }
        }
        graph.edge_weight[ei] = self_weight + max_downstream;
    }
}

#[cfg(test)]
mod tests {
    use jonin_graph::{
        edge_flags, BindingRange, EdgeSpec, GraphBuilder, PathStyle, PoolId, RuleId, ScopeId,
    };

    use super::*;

    #[test]
    fn edge_weight_heuristic_matches_four_tiers() {
        assert_eq!(edge_weight_heuristic(true, 120_000), TIER_PHONY);
        assert_eq!(edge_weight_heuristic(false, -1), TIER_SHORT);
        assert_eq!(edge_weight_heuristic(false, 0), TIER_SHORT);
        assert_eq!(
            edge_weight_heuristic(false, SHORT_CUTOFF_MS - 1),
            TIER_SHORT
        );
        assert_eq!(edge_weight_heuristic(false, SHORT_CUTOFF_MS), TIER_MEDIUM);
        assert_eq!(
            edge_weight_heuristic(false, MEDIUM_CUTOFF_MS - 1),
            TIER_MEDIUM
        );
        assert_eq!(edge_weight_heuristic(false, MEDIUM_CUTOFF_MS), TIER_HEAVY);
        assert_eq!(
            edge_weight_heuristic(false, HEAVY_CUTOFF_MS - 1),
            TIER_HEAVY
        );
        assert_eq!(edge_weight_heuristic(false, HEAVY_CUTOFF_MS), TIER_MASSIVE);
    }

    #[test]
    fn critical_path_dp_propagates_max_downstream_weight() {
        let mut b = GraphBuilder::new(PathStyle::Posix);
        let cc = b
            .add_rule(String::from("cc"), BindingRange::EMPTY)
            .expect("rule");
        let src_a = b.intern_node("a.c");
        let src_b = b.intern_node("b.c");
        let obj_a = b.intern_node("a.o");
        let obj_b = b.intern_node("b.o");
        let app = b.intern_node("app");
        let all = b.intern_node("all");

        let ea = b
            .add_edge(EdgeSpec {
                rule: cc,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[src_a],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[obj_a],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("ea");
        let eb = b
            .add_edge(EdgeSpec {
                rule: cc,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[src_b],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[obj_b],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("eb");
        let elink = b
            .add_edge(EdgeSpec {
                rule: cc,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: 0,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[obj_a, obj_b],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[app],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("elink");
        let ephony = b
            .add_edge(EdgeSpec {
                rule: RuleId::PHONY,
                scope: ScopeId::ROOT,
                pool: PoolId::DEFAULT,
                flags: edge_flags::PHONY,
                bindings: BindingRange::EMPTY,
                explicit_inputs: &[app],
                implicit_inputs: &[],
                order_only_inputs: &[],
                explicit_outputs: &[all],
                implicit_outputs: &[],
                validations: &[],
            })
            .expect("ephony");

        let mut graph = b.finish();
        let topo = [ea, eb, elink, ephony];
        let elapsed = |_: &Graph, e| {
            if e == ea {
                20_000
            } else if e == eb {
                -1
            } else if e == elink {
                90_000
            } else {
                0
            }
        };
        compute_critical_path_weights(&mut graph, &topo, EdgeWeighting::Tiers, elapsed);

        assert_eq!(graph.edge_weight[ephony.0 as usize], TIER_PHONY);
        assert_eq!(graph.edge_weight[elink.0 as usize], TIER_MASSIVE);
        assert_eq!(graph.edge_weight[ea.0 as usize], TIER_HEAVY + TIER_MASSIVE);
        assert_eq!(graph.edge_weight[eb.0 as usize], TIER_SHORT + TIER_MASSIVE);

        compute_critical_path_weights(&mut graph, &topo, EdgeWeighting::Duration, elapsed);

        assert_eq!(graph.edge_weight[ephony.0 as usize], 0);
        assert_eq!(graph.edge_weight[elink.0 as usize], 90_000);
        assert_eq!(graph.edge_weight[ea.0 as usize], 110_000);
        assert_eq!(graph.edge_weight[eb.0 as usize], 90_001);
    }
}
