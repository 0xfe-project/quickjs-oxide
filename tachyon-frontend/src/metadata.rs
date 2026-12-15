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

/// TypeScript typed-array annotation kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedArrayKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

/// Lightweight TypeScript type hint collected before type erasure.
///
/// These hints are advisory metadata for AOT specialization and guards;
/// they never alter JavaScript runtime semantics on their own.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TsTypeHint {
    Number,
    Boolean,
    String,
    BigInt,
    Null,
    Undefined,
    Void,
    Symbol,
    Object,
    Array(Option<Box<TsTypeHint>>),
    TypedArray(TypedArrayKind),
}

/// Statically folded compile-time value for immutable `const` bindings.
#[derive(Clone, Debug)]
pub enum ConstValue {
    Number(f64),
    Boolean(bool),
    String(String),
    Null,
    Undefined,
}

impl PartialEq for ConstValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Null, Self::Null) | (Self::Undefined, Self::Undefined) => true,
            _ => false,
        }
    }
}

impl Eq for ConstValue {}

/// Intra-procedural primitive value representation inferred from JS value flow.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrimitiveType {
    /// Guaranteed 32-bit signed integer (excluding `-0.0`).
    I32,
    /// Guaranteed IEEE-754 double-precision number.
    F64,
    /// Arbitrary boxed JavaScript value.
    #[default]
    JsVal,
}

impl PrimitiveType {
    /// Lattice join of two primitive types.
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::I32, Self::I32) => Self::I32,
            (Self::I32 | Self::F64, Self::I32 | Self::F64) => Self::F64,
            _ => Self::JsVal,
        }
    }
}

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
    /// Optional TypeScript type annotation attached to this binding before erasure.
    pub ts_type: Option<TsTypeHint>,
    /// Statically folded constant value for non-mutated `const` bindings.
    pub known_value: Option<ConstValue>,
    /// Sound primitive type inferred from local assignments and initializers.
    pub local_type: PrimitiveType,
}

/// Parameter type hint extracted from a function or arrow parameter list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParamTypeMetadata {
    pub symbol_id: Option<u32>,
    pub name: Option<String>,
    pub ts_type: Option<TsTypeHint>,
    pub optional: bool,
    pub rest: bool,
}

/// Function-level type hints collected before TS type erasure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionTypeMetadata {
    pub node_id: NodeId,
    pub scope_id: Option<u32>,
    /// Binding `symbol_id` of a named function or the variable initialized with it.
    pub symbol_id: Option<u32>,
    pub params: Vec<ParamTypeMetadata>,
    pub return_type: Option<TsTypeHint>,
    pub inferred_return_type: PrimitiveType,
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
    /// Function parameter and return type hints collected before transformation.
    pub functions: Vec<FunctionTypeMetadata>,
}

impl TachyonMetadata {
    /// Look up a binding by its stable OXC `symbol_id`.
    #[must_use]
    pub fn binding_by_symbol(&self, symbol_id: u32) -> Option<&BindingMetadata> {
        if let Some(binding) = self.bindings.get(symbol_id as usize)
            && binding.symbol_id == symbol_id
        {
            return Some(binding);
        }
        self.bindings
            .iter()
            .find(|binding| binding.symbol_id == symbol_id)
    }

    /// Look up function type metadata by its bound `symbol_id`.
    #[must_use]
    pub fn function_by_symbol(&self, symbol_id: u32) -> Option<&FunctionTypeMetadata> {
        self.functions
            .iter()
            .find(|function| function.symbol_id == Some(symbol_id))
    }

    /// Look up function type metadata by its OXC `NodeId`.
    #[must_use]
    pub fn function_by_node(&self, node_id: NodeId) -> Option<&FunctionTypeMetadata> {
        self.functions
            .iter()
            .find(|function| function.node_id == node_id)
    }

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
        for function in &self.functions {
            if function.node_id.0 as usize >= self.nodes.len() {
                return Err(format!(
                    "function metadata refers to missing OXC node {}",
                    function.node_id.0
                ));
            }
            if let Some(symbol_id) = function.symbol_id
                && self.binding_by_symbol(symbol_id).is_none()
            {
                return Err(format!(
                    "function metadata refers to missing symbol {symbol_id}"
                ));
            }
            for param in &function.params {
                if let Some(symbol_id) = param.symbol_id
                    && self.binding_by_symbol(symbol_id).is_none()
                {
                    return Err(format!(
                        "function parameter metadata refers to missing symbol {symbol_id}"
                    ));
                }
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
