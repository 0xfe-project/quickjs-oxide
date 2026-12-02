//! Stable, owned metadata associated with one OXC parse.

/// A half-open UTF-8 byte range in the original source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SourceSpan {
    pub start: u32,
    pub end: u32,
}

/// A preorder node identifier. It is stable for a stable OXC AST.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct NodeId(pub u32);

/// One AST node retained independently of OXC's allocator lifetime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeMetadata {
    pub id: NodeId,
    pub kind: &'static str,
    pub span: SourceSpan,
    pub scope_id: Option<u32>,
}

/// One lexical binding from OXC Semantic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingMetadata {
    pub symbol_id: u32,
    pub name: String,
    pub span: SourceSpan,
    pub scope_id: u32,
    pub declaration_node_id: u32,
    pub mutated: bool,
}

/// Sidecar data. None of these fields changes interpreter behavior.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TachyonMetadata {
    pub nodes: Vec<NodeMetadata>,
    pub bindings: Vec<BindingMetadata>,
    /// Root Stack IR instruction -> smallest containing OXC node.
    /// Transformed sources leave these entries empty because their offsets differ.
    pub instruction_nodes: Vec<Option<NodeId>>,
    pub transformed: bool,
}

impl TachyonMetadata {
    /// Check owned IDs and source ranges before the sidecar crosses an API boundary.
    pub fn validate(&self, source_len: usize) -> Result<(), String> {
        for (index, node) in self.nodes.iter().enumerate() {
            if node.id.0 as usize != index {
                return Err(format!("non-contiguous OXC node ID at index {index}"));
            }
            validate_span(node.span, source_len, "node")?;
        }
        if self
            .instruction_nodes
            .iter()
            .flatten()
            .any(|id| id.0 as usize >= self.nodes.len())
        {
            return Err("instruction refers to a missing OXC node".to_owned());
        }
        for binding in &self.bindings {
            validate_span(binding.span, source_len, "binding")?;
            if binding.declaration_node_id as usize >= self.nodes.len() {
                return Err(format!(
                    "binding {} refers to missing OXC node {}",
                    binding.name, binding.declaration_node_id
                ));
            }
        }
        Ok(())
    }
}

fn validate_span(span: SourceSpan, source_len: usize, what: &str) -> Result<(), String> {
    if span.start > span.end || span.end as usize > source_len {
        return Err(format!(
            "invalid {what} source span {}..{} for {source_len} bytes",
            span.start, span.end
        ));
    }
    Ok(())
}
