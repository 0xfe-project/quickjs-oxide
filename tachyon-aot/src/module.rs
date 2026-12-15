//! Validated `AotModule`, function descriptors, shape/string pools, and ABI symbol table.

use std::fmt;

use crate::ir::{AbiSymbolId, Effects, FuncId, LocalId, SafepointId, ShapeDescId, Stmt, StringId, ValType};

/// Local variable or parameter declaration inside an `AotFunction`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalDecl {
    pub id: LocalId,
    pub name: String,
    pub ty: ValType,
    pub is_param: bool,
    pub symbol_id: Option<u32>,
}

/// Captured upvalue slot in a closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpvalueDecl {
    pub slot: u32,
    pub name: String,
    pub ty: ValType,
}

/// Reason a function cannot be AOT-compiled and must fall back to the interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FallbackReason {
    AsyncFunction,
    GeneratorFunction,
    WithStatement,
    DirectEval,
    UnsupportedSyntax(String),
    UnsupportedExpression(String),
    UnsupportedPattern(String),
}

impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AsyncFunction => f.write_str("async function falls back to interpreter"),
            Self::GeneratorFunction => f.write_str("generator function falls back to interpreter"),
            Self::WithStatement => f.write_str("with statement falls back to interpreter"),
            Self::DirectEval => f.write_str("direct eval falls back to interpreter"),
            Self::UnsupportedSyntax(s) => write!(f, "unsupported syntax: {s}"),
            Self::UnsupportedExpression(s) => write!(f, "unsupported expression: {s}"),
            Self::UnsupportedPattern(s) => write!(f, "unsupported binding pattern: {s}"),
        }
    }
}

/// Safepoint GC rooting plan computed by target-independent liveness analysis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SafepointRootPlan {
    pub id: SafepointId,
    /// Sorted, deduplicated `jsval` locals live across this safepoint.
    /// Backends push these onto `RootStack` before the call and truncate after.
    pub live_jsvals: Vec<LocalId>,
    /// Whether a `root_mark` / `root_truncate` pair is required.
    pub root_mark_required: bool,
}

/// Lowering outcome of one function in an `AotModule`.
#[derive(Clone, Debug, PartialEq)]
pub enum FunctionLowering {
    Compiled {
        body: Vec<Stmt>,
        safepoints: Vec<SafepointRootPlan>,
    },
    Fallback {
        reason: FallbackReason,
    },
}

/// One JavaScript function (or top-level script entry) in an `AotModule`.
#[derive(Clone, Debug, PartialEq)]
pub struct AotFunction {
    pub id: FuncId,
    pub name: Option<String>,
    pub params: Vec<LocalId>,
    pub locals: Vec<LocalDecl>,
    pub upvalues: Vec<UpvalueDecl>,
    pub return_type: ValType,
    pub lowering: FunctionLowering,
}

impl AotFunction {
    #[must_use]
    pub fn is_compiled(&self) -> bool {
        matches!(self.lowering, FunctionLowering::Compiled { .. })
    }

    #[must_use]
    pub fn fallback_reason(&self) -> Option<&FallbackReason> {
        match &self.lowering {
            FunctionLowering::Fallback { reason } => Some(reason),
            FunctionLowering::Compiled { .. } => None,
        }
    }

    #[must_use]
    pub fn local(&self, id: LocalId) -> Option<&LocalDecl> {
        self.locals.get(id.0 as usize)
    }
}

/// Compile-time object shape descriptor for `NewObj(keys)` and shape guards.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShapeDescriptor {
    pub id: ShapeDescId,
    pub keys: Vec<StringId>,
}

/// Target-agnostic runtime ABI symbol descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AbiSymbol {
    pub id: AbiSymbolId,
    pub name: String,
    pub param_types: Vec<ValType>,
    pub return_type: ValType,
    pub fx: Effects,
    pub may_throw: bool,
}

/// Validation error returned when an `AotModule` violates structural invariants.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationError {
    pub message: String,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Complete target-independent AOT compilation unit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AotModule {
    pub functions: Vec<AotFunction>,
    pub strings: Vec<String>,
    pub shapes: Vec<ShapeDescriptor>,
    pub abi_symbols: Vec<AbiSymbol>,
    pub entry_function: Option<FuncId>,
}

impl AotModule {
    #[must_use]
    pub fn new() -> Self {
        let mut module = Self::default();
        module.register_default_abi_symbols();
        module
    }

    /// Pre-registers the core `tachyon_abi_v1` symbol signatures (target-agnostic).
    fn register_default_abi_symbols(&mut self) {
        let defs: &[(&str, &[ValType], ValType, Effects, bool)] = &[
            (
                "tachyon_root_mark",
                &[ValType::Ptr],
                ValType::U32,
                Effects::NONE,
                false,
            ),
            (
                "tachyon_root_push",
                &[ValType::Ptr, ValType::JsVal],
                ValType::None,
                Effects::WRITE_MEM,
                false,
            ),
            (
                "tachyon_root_truncate",
                &[ValType::Ptr, ValType::U32],
                ValType::None,
                Effects::WRITE_MEM,
                false,
            ),
            (
                "tachyon_new_object_lit",
                &[ValType::Ptr, ValType::Ptr, ValType::Ptr, ValType::U32],
                ValType::JsVal,
                Effects::CALL | Effects::WRITE_MEM,
                true,
            ),
            (
                "tachyon_get_prop",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal],
                ValType::JsVal,
                Effects::CALL | Effects::READ_MEM,
                true,
            ),
            (
                "tachyon_set_prop",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal, ValType::JsVal],
                ValType::None,
                Effects::CALL | Effects::WRITE_MEM,
                true,
            ),
            (
                "tachyon_obj_shape",
                &[ValType::Ptr, ValType::JsVal],
                ValType::U32,
                Effects::READ_MEM,
                false,
            ),
            (
                "tachyon_obj_slot_get",
                &[ValType::Ptr, ValType::JsVal, ValType::U32],
                ValType::JsVal,
                Effects::READ_MEM,
                false,
            ),
            (
                "tachyon_obj_slot_set",
                &[ValType::Ptr, ValType::JsVal, ValType::U32, ValType::JsVal],
                ValType::I32,
                Effects::WRITE_MEM,
                false,
            ),
            (
                "tachyon_call",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal, ValType::Ptr, ValType::U32],
                ValType::JsVal,
                Effects::CALL,
                true,
            ),
            (
                "tachyon_add",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal],
                ValType::JsVal,
                Effects::CALL,
                true,
            ),
            (
                "tachyon_eq",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal],
                ValType::I32,
                Effects::CALL,
                true,
            ),
            (
                "tachyon_strict_eq",
                &[ValType::Ptr, ValType::JsVal, ValType::JsVal],
                ValType::I32,
                Effects::READ_MEM,
                false,
            ),
            (
                "tachyon_cmp",
                &[ValType::Ptr, ValType::I32, ValType::JsVal, ValType::JsVal],
                ValType::I32,
                Effects::CALL,
                true,
            ),
            (
                "tachyon_throw",
                &[ValType::Ptr, ValType::JsVal],
                ValType::None,
                Effects::CALL,
                true,
            ),
            (
                "tachyon_take_exception",
                &[ValType::Ptr],
                ValType::JsVal,
                Effects::READ_MEM | Effects::WRITE_MEM,
                false,
            ),
            (
                "tachyon_to_number",
                &[ValType::Ptr, ValType::JsVal],
                ValType::F64,
                Effects::CALL,
                true,
            ),
        ];
        for &(name, params, ret, fx, may_throw) in defs {
            self.intern_abi_symbol(name, params.to_vec(), ret, fx, may_throw);
        }
    }

    pub fn intern_string(&mut self, value: &str) -> StringId {
        if let Some((idx, _)) = self.strings.iter().enumerate().find(|(_, s)| s.as_str() == value) {
            return StringId(idx as u32);
        }
        let id = StringId(self.strings.len() as u32);
        self.strings.push(value.to_owned());
        id
    }

    pub fn intern_shape(&mut self, keys: Vec<StringId>) -> ShapeDescId {
        if let Some(existing) = self.shapes.iter().find(|s| s.keys == keys) {
            return existing.id;
        }
        let id = ShapeDescId(self.shapes.len() as u32);
        self.shapes.push(ShapeDescriptor { id, keys });
        id
    }

    pub fn intern_abi_symbol(
        &mut self,
        name: &str,
        param_types: Vec<ValType>,
        return_type: ValType,
        fx: Effects,
        may_throw: bool,
    ) -> AbiSymbolId {
        if let Some(existing) = self.abi_symbols.iter().find(|s| s.name == name) {
            return existing.id;
        }
        let id = AbiSymbolId(self.abi_symbols.len() as u32);
        self.abi_symbols.push(AbiSymbol {
            id,
            name: name.to_owned(),
            param_types,
            return_type,
            fx,
            may_throw,
        });
        id
    }

    #[must_use]
    pub fn abi_symbol_by_name(&self, name: &str) -> Option<AbiSymbolId> {
        self.abi_symbols.iter().find(|s| s.name == name).map(|s| s.id)
    }

    /// Validate pool indices, local declarations, shape keys, and safepoint root plans.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(entry) = self.entry_function
            && entry.0 as usize >= self.functions.len() {
                return Err(ValidationError {
                    message: format!("entry function {:?} out of bounds", entry),
                });
            }
        for (i, shape) in self.shapes.iter().enumerate() {
            if shape.id.0 as usize != i {
                return Err(ValidationError {
                    message: format!("shape descriptor id mismatch at index {i}"),
                });
            }
            for key in &shape.keys {
                if key.0 as usize >= self.strings.len() {
                    return Err(ValidationError {
                        message: format!("shape {i} references out-of-bounds string {:?}", key),
                    });
                }
            }
        }
        for (i, sym) in self.abi_symbols.iter().enumerate() {
            if sym.id.0 as usize != i {
                return Err(ValidationError {
                    message: format!("ABI symbol id mismatch at index {i}"),
                });
            }
        }
        for (i, func) in self.functions.iter().enumerate() {
            if func.id.0 as usize != i {
                return Err(ValidationError {
                    message: format!("function id mismatch at index {i}"),
                });
            }
            for (li, local) in func.locals.iter().enumerate() {
                if local.id.0 as usize != li {
                    return Err(ValidationError {
                        message: format!("function {i} local id mismatch at index {li}"),
                    });
                }
            }
            for &param in &func.params {
                if param.0 as usize >= func.locals.len() {
                    return Err(ValidationError {
                        message: format!("function {i} param {:?} out of bounds", param),
                    });
                }
            }
            if let FunctionLowering::Compiled { safepoints, .. } = &func.lowering {
                for (si, sp) in safepoints.iter().enumerate() {
                    if sp.id.0 as usize != si {
                        return Err(ValidationError {
                            message: format!("function {i} safepoint id mismatch at index {si}"),
                        });
                    }
                    for &loc in &sp.live_jsvals {
                        let Some(decl) = func.local(loc) else {
                            return Err(ValidationError {
                                message: format!(
                                    "function {i} safepoint {si} references unknown local {:?}",
                                    loc
                                ),
                            });
                        };
                        if !decl.ty.needs_gc_root() {
                            return Err(ValidationError {
                                message: format!(
                                    "function {i} safepoint {si} roots non-jsval local {:?} ({})",
                                    loc, decl.ty
                                ),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
