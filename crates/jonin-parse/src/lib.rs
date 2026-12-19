pub mod lexer;

use jonin_graph::Graph;

pub use lexer::{Lexer, ParseError, Token};

pub fn parse_str(_input: &str) -> Result<Graph, ParseError> {
    Ok(Graph::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_manifest_parses() {
        let graph = parse_str("").expect("empty manifest should parse");
        assert_eq!(graph.node_count(), 0);
        assert_eq!(graph.edge_count(), 0);
    }
}
