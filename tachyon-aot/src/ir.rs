//! Minimal structured AOT IR with value types, effect bitmasks, and build-time constant folding.
//!
//! Modeled after Porffor's flat structured IR tree: expressions and statements carry
//! their value type and OR-merged side-effect bitmask, and constructors fold constant
//! operations immediately at build time without a separate post-hoc folding pass.

use std::fmt;
use std::ops::{BitOr, BitOrAssign};

use tachyon_frontend::TypedArrayKind;

/// Primitive and boxed value types in Tachyon AOT IR.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ValType {
    /// Statement or void expression.
    #[default]
    None,
    /// Unboxed 32-bit signed integer.
    I32,
    /// Unboxed 32-bit unsigned integer.
    U32,
    /// Unboxed IEEE-754 double-precision float.
    F64,
    /// Boxed 64-bit `tachyon_core::Value` (requires GC rooting across safepoints).
    JsVal,
    /// Raw heap/arena reference or opaque handle pointer.
    Ptr,
}

impl ValType {
    #[must_use]
    pub const fn is_numeric(self) -> bool {
        matches!(self, Self::I32 | Self::U32 | Self::F64)
    }

    #[must_use]
    pub const fn is_int(self) -> bool {
        matches!(self, Self::I32 | Self::U32)
    }

    #[must_use]
    pub const fn needs_gc_root(self) -> bool {
        matches!(self, Self::JsVal)
    }
}

impl fmt::Display for ValType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::I32 => f.write_str("i32"),
            Self::U32 => f.write_str("u32"),
            Self::F64 => f.write_str("f64"),
            Self::JsVal => f.write_str("jsval"),
            Self::Ptr => f.write_str("ptr"),
        }
    }
}

/// Side-effect bitmask propagated bottom-up through IR constructors.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Effects(u8);

impl Effects {
    pub const NONE: Self = Self(0);
    /// Reads heap or object memory.
    pub const READ_MEM: Self = Self(1 << 0);
    /// Writes heap or object memory.
    pub const WRITE_MEM: Self = Self(1 << 1);
    /// May call into runtime/JS (may allocate, trigger GC, or throw).
    pub const CALL: Self = Self(1 << 2);
    /// Reads a global binding.
    pub const READ_GLOBAL: Self = Self(1 << 3);
    /// Writes a local variable (prevents reordering expressions across it).
    pub const WRITE_LOCAL: Self = Self(1 << 4);

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn is_pure(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn may_gc(self) -> bool {
        self.contains(Self::CALL)
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for Effects {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Effects {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl fmt::Display for Effects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_pure() {
            return f.write_str("none");
        }
        let mut first = true;
        let flags = [
            (Self::READ_MEM, "R"),
            (Self::WRITE_MEM, "W"),
            (Self::CALL, "C"),
            (Self::READ_GLOBAL, "G"),
            (Self::WRITE_LOCAL, "L"),
        ];
        for (flag, tag) in flags {
            if self.contains(flag) {
                if !first {
                    f.write_str("|")?;
                }
                f.write_str(tag)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// Alias matching Porffor's `FX` naming convention.
pub type FX = Effects;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LocalId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FuncId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct StringId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ShapeDescId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AbiSymbolId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SafepointId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LabelId(pub u32);

/// Compile-time constant literal.
#[derive(Clone, Copy, Debug)]
pub enum ConstLit {
    I32(i32),
    U32(u32),
    F64(f64),
    Bool(bool),
    Null,
    Undefined,
    String(StringId),
}

impl PartialEq for ConstLit {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::U32(a), Self::U32(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a.to_bits() == b.to_bits(),
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Null, Self::Null) | (Self::Undefined, Self::Undefined) => true,
            (Self::String(a), Self::String(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for ConstLit {}

impl ConstLit {
    #[must_use]
    pub const fn val_type(self) -> ValType {
        match self {
            Self::I32(_) | Self::Bool(_) => ValType::I32,
            Self::U32(_) => ValType::U32,
            Self::F64(_) => ValType::F64,
            Self::Null | Self::Undefined | Self::String(_) => ValType::JsVal,
        }
    }
}

/// Binary operators (primitive and JS slow-path).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// Generic JS `+` (number addition or string concatenation; may allocate/throw).
    JsAdd,
    /// Generic JS `==` (abstract equality; may call ToPrimitive).
    JsEq,
    /// Generic JS `===` (strict equality; no GC).
    JsStrictEq,
    /// Generic JS relational comparisons (may call ToPrimitive).
    JsLt,
    JsLe,
    JsGt,
    JsGe,
}

impl BinOp {
    #[must_use]
    pub const fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq
                | Self::Ne
                | Self::Lt
                | Self::Le
                | Self::Gt
                | Self::Ge
                | Self::JsEq
                | Self::JsStrictEq
                | Self::JsLt
                | Self::JsLe
                | Self::JsGt
                | Self::JsGe
        )
    }

    #[must_use]
    pub const fn may_call(self) -> bool {
        matches!(
            self,
            Self::JsAdd | Self::JsEq | Self::JsLt | Self::JsLe | Self::JsGt | Self::JsGe
        )
    }
}

/// Unary operators.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum UnOp {
    Neg,
    Not,
    BitNot,
    Abs,
    Floor,
    Ceil,
    Trunc,
    Round,
    Sqrt,
    JsTruthy,
    JsTypeof,
    JsToNumber,
}

impl UnOp {
    #[must_use]
    pub const fn may_call(self) -> bool {
        matches!(self, Self::JsToNumber)
    }
}

/// Primitive and boxing/unboxing conversions.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ConvertOp {
    I32ToF64,
    U32ToF64,
    F64ToI32,
    F64ToU32,
    I32ToU32,
    U32ToI32,
    BoxI32,
    BoxU32,
    BoxF64,
    BoxBool,
    UnboxI32,
    UnboxF64,
    UnboxBool,
}

impl ConvertOp {
    #[must_use]
    pub const fn result_type(self) -> ValType {
        match self {
            Self::I32ToF64 | Self::U32ToF64 | Self::UnboxF64 => ValType::F64,
            Self::F64ToI32 | Self::U32ToI32 | Self::UnboxI32 | Self::UnboxBool => ValType::I32,
            Self::F64ToU32 | Self::I32ToU32 => ValType::U32,
            Self::BoxI32 | Self::BoxU32 | Self::BoxF64 | Self::BoxBool => ValType::JsVal,
        }
    }
}

/// Property access key: static interned name or computed expression.
#[derive(Clone, Debug, PartialEq)]
pub enum PropKey {
    Named(StringId),
    Computed(Box<Expr>),
}

impl PropKey {
    #[must_use]
    pub fn fx(&self) -> Effects {
        match self {
            Self::Named(_) => Effects::NONE,
            Self::Computed(expr) => expr.fx,
        }
    }
}

/// Expression node with its value type and OR-merged side-effect bitmask.
#[derive(Clone, Debug, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: ValType,
    pub fx: Effects,
}

/// Structured expression kinds.
#[derive(Clone, Debug, PartialEq)]
pub enum ExprKind {
    Const(ConstLit),
    Local(LocalId),
    GlobalGet {
        name: StringId,
    },
    UpvalueGet {
        slot: u32,
    },
    This,
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        safepoint: Option<SafepointId>,
    },
    Unary {
        op: UnOp,
        arg: Box<Expr>,
        safepoint: Option<SafepointId>,
    },
    Convert {
        op: ConvertOp,
        arg: Box<Expr>,
    },
    Select {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    /// Directly synthesized object literal `{ k0: v0, k1: v1, ... }`.
    /// Keys live in `AotModule::shapes[shape]` rather than being split into define-field ops.
    NewObj {
        shape: ShapeDescId,
        values: Vec<Expr>,
        safepoint: Option<SafepointId>,
    },
    NewArray {
        elements: Vec<Expr>,
        safepoint: Option<SafepointId>,
    },
    NewTypedArray {
        kind: TypedArrayKind,
        arg: Box<Expr>,
        safepoint: Option<SafepointId>,
    },
    PropGet {
        object: Box<Expr>,
        key: PropKey,
        safepoint: Option<SafepointId>,
    },
    ElemGet {
        container: Box<Expr>,
        index: Box<Expr>,
        typed: Option<TypedArrayKind>,
        safepoint: Option<SafepointId>,
    },
    LenGet {
        container: Box<Expr>,
    },
    CallDirect {
        func: FuncId,
        args: Vec<Expr>,
        safepoint: Option<SafepointId>,
    },
    CallDynamic {
        callee: Box<Expr>,
        this_arg: Option<Box<Expr>>,
        args: Vec<Expr>,
        is_new: bool,
        safepoint: Option<SafepointId>,
    },
    CallAbi {
        symbol: AbiSymbolId,
        args: Vec<Expr>,
        safepoint: Option<SafepointId>,
    },
    MakeClosure {
        func: FuncId,
        captures: Vec<Expr>,
        safepoint: Option<SafepointId>,
    },
}

impl Expr {
    #[must_use]
    pub const fn const_i32(v: i32) -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::I32(v)),
            ty: ValType::I32,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_u32(v: u32) -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::U32(v)),
            ty: ValType::U32,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_f64(v: f64) -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::F64(v)),
            ty: ValType::F64,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_bool(v: bool) -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::Bool(v)),
            ty: ValType::I32,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_null() -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::Null),
            ty: ValType::JsVal,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_undefined() -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::Undefined),
            ty: ValType::JsVal,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn const_string(id: StringId) -> Self {
        Self {
            kind: ExprKind::Const(ConstLit::String(id)),
            ty: ValType::JsVal,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn local(id: LocalId, ty: ValType) -> Self {
        Self {
            kind: ExprKind::Local(id),
            ty,
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn global_get(name: StringId) -> Self {
        Self {
            kind: ExprKind::GlobalGet { name },
            ty: ValType::JsVal,
            fx: Effects::READ_GLOBAL,
        }
    }

    #[must_use]
    pub const fn upvalue_get(slot: u32, ty: ValType) -> Self {
        Self {
            kind: ExprKind::UpvalueGet { slot },
            ty,
            fx: Effects::READ_MEM,
        }
    }

    #[must_use]
    pub const fn this_val() -> Self {
        Self {
            kind: ExprKind::This,
            ty: ValType::JsVal,
            fx: Effects::NONE,
        }
    }

    /// Construct a binary expression with build-time constant folding.
    #[must_use]
    pub fn binary(op: BinOp, operand_ty: ValType, lhs: Self, rhs: Self) -> Self {
        if let Some(folded) = fold_binary(op, operand_ty, &lhs, &rhs) {
            return folded;
        }
        let ty = if op.is_comparison() {
            ValType::I32
        } else if matches!(op, BinOp::JsAdd) {
            ValType::JsVal
        } else {
            operand_ty
        };
        let mut fx = lhs.fx | rhs.fx;
        if op.may_call() {
            fx |= Effects::CALL;
        }
        Self {
            kind: ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                safepoint: None,
            },
            ty,
            fx,
        }
    }

    /// Construct a unary expression with build-time constant folding.
    #[must_use]
    pub fn unary(op: UnOp, result_ty: ValType, arg: Self) -> Self {
        if let Some(folded) = fold_unary(op, result_ty, &arg) {
            return folded;
        }
        let mut fx = arg.fx;
        if op.may_call() {
            fx |= Effects::CALL;
        }
        Self {
            kind: ExprKind::Unary {
                op,
                arg: Box::new(arg),
                safepoint: None,
            },
            ty: result_ty,
            fx,
        }
    }

    /// Construct a conversion with build-time constant folding and box/unbox cancellation.
    #[must_use]
    pub fn convert(op: ConvertOp, arg: Self) -> Self {
        if let Some(folded) = fold_convert(op, &arg) {
            return folded;
        }
        // Cancel redundant round-trip Box/Unbox when inner expression is pure.
        if arg.fx.is_pure()
            && let ExprKind::Convert { op: inner_op, arg: inner } = &arg.kind {
                let cancels = matches!(
                    (op, *inner_op),
                    (ConvertOp::UnboxI32, ConvertOp::BoxI32)
                        | (ConvertOp::UnboxF64, ConvertOp::BoxF64)
                        | (ConvertOp::UnboxBool, ConvertOp::BoxBool)
                );
                if cancels {
                    return (**inner).clone();
                }
            }
        let ty = op.result_type();
        let fx = arg.fx;
        Self {
            kind: ExprKind::Convert {
                op,
                arg: Box::new(arg),
            },
            ty,
            fx,
        }
    }

    /// Construct a conditional select expression, folding constant conditions when safe.
    #[must_use]
    pub fn select(cond: Self, then_expr: Self, else_expr: Self) -> Self {
        if let Some(truth) = const_truthiness(&cond) {
            if truth && else_expr.fx.is_pure() {
                return then_expr;
            }
            if !truth && then_expr.fx.is_pure() {
                return else_expr;
            }
        }
        let ty = if then_expr.ty == else_expr.ty {
            then_expr.ty
        } else {
            ValType::JsVal
        };
        let fx = cond.fx | then_expr.fx | else_expr.fx;
        Self {
            kind: ExprKind::Select {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            },
            ty,
            fx,
        }
    }

    /// Construct a synthesized object literal `NewObj(keys)`.
    #[must_use]
    pub fn new_obj(shape: ShapeDescId, values: Vec<Self>) -> Self {
        let mut fx = Effects::CALL | Effects::WRITE_MEM;
        for v in &values {
            fx |= v.fx;
        }
        Self {
            kind: ExprKind::NewObj {
                shape,
                values,
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }

    #[must_use]
    pub fn new_array(elements: Vec<Self>) -> Self {
        let mut fx = Effects::CALL | Effects::WRITE_MEM;
        for e in &elements {
            fx |= e.fx;
        }
        Self {
            kind: ExprKind::NewArray {
                elements,
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }

    #[must_use]
    pub fn new_typed_array(kind: TypedArrayKind, arg: Self) -> Self {
        let fx = Effects::CALL | Effects::WRITE_MEM | arg.fx;
        Self {
            kind: ExprKind::NewTypedArray {
                kind,
                arg: Box::new(arg),
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }

    #[must_use]
    pub fn prop_get(object: Self, key: PropKey) -> Self {
        let fx = Effects::READ_MEM | Effects::CALL | object.fx | key.fx();
        Self {
            kind: ExprKind::PropGet {
                object: Box::new(object),
                key,
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }

    #[must_use]
    pub fn elem_get(container: Self, index: Self, typed: Option<TypedArrayKind>) -> Self {
        let mut fx = Effects::READ_MEM | container.fx | index.fx;
        let ty = match typed {
            Some(
                TypedArrayKind::Int8
                | TypedArrayKind::Uint8
                | TypedArrayKind::Uint8Clamped
                | TypedArrayKind::Int16
                | TypedArrayKind::Uint16
                | TypedArrayKind::Int32,
            ) => ValType::I32,
            Some(TypedArrayKind::Uint32) => ValType::U32,
            Some(TypedArrayKind::Float32 | TypedArrayKind::Float64) => ValType::F64,
            Some(TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64) | None => {
                fx |= Effects::CALL;
                ValType::JsVal
            }
        };
        Self {
            kind: ExprKind::ElemGet {
                container: Box::new(container),
                index: Box::new(index),
                typed,
                safepoint: None,
            },
            ty,
            fx,
        }
    }

    #[must_use]
    pub fn len_get(container: Self) -> Self {
        let fx = Effects::READ_MEM | container.fx;
        Self {
            kind: ExprKind::LenGet {
                container: Box::new(container),
            },
            ty: ValType::I32,
            fx,
        }
    }

    #[must_use]
    pub fn call_direct(func: FuncId, args: Vec<Self>, return_ty: ValType) -> Self {
        let mut fx = Effects::CALL;
        for a in &args {
            fx |= a.fx;
        }
        Self {
            kind: ExprKind::CallDirect {
                func,
                args,
                safepoint: None,
            },
            ty: return_ty,
            fx,
        }
    }

    #[must_use]
    pub fn call_dynamic(
        callee: Self,
        this_arg: Option<Self>,
        args: Vec<Self>,
        is_new: bool,
    ) -> Self {
        let mut fx = Effects::CALL | callee.fx;
        if let Some(t) = &this_arg {
            fx |= t.fx;
        }
        for a in &args {
            fx |= a.fx;
        }
        Self {
            kind: ExprKind::CallDynamic {
                callee: Box::new(callee),
                this_arg: this_arg.map(Box::new),
                args,
                is_new,
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }

    #[must_use]
    pub fn call_abi(
        symbol: AbiSymbolId,
        args: Vec<Self>,
        return_ty: ValType,
        symbol_fx: Effects,
    ) -> Self {
        let mut fx = symbol_fx;
        for a in &args {
            fx |= a.fx;
        }
        Self {
            kind: ExprKind::CallAbi {
                symbol,
                args,
                safepoint: None,
            },
            ty: return_ty,
            fx,
        }
    }

    #[must_use]
    pub fn make_closure(func: FuncId, captures: Vec<Self>) -> Self {
        let mut fx = Effects::CALL | Effects::WRITE_MEM;
        for c in &captures {
            fx |= c.fx;
        }
        Self {
            kind: ExprKind::MakeClosure {
                func,
                captures,
                safepoint: None,
            },
            ty: ValType::JsVal,
            fx,
        }
    }
}

/// One `case` arm inside a structured `Switch` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct SwitchCase {
    pub test: Expr,
    pub body: Vec<Stmt>,
}

/// Statement node with OR-merged side-effect bitmask.
#[derive(Clone, Debug, PartialEq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub fx: Effects,
}

/// Structured statement kinds.
#[derive(Clone, Debug, PartialEq)]
pub enum StmtKind {
    Expr(Expr),
    AssignLocal {
        local: LocalId,
        value: Expr,
    },
    AssignGlobal {
        name: StringId,
        value: Expr,
        safepoint: Option<SafepointId>,
    },
    AssignUpvalue {
        slot: u32,
        value: Expr,
    },
    PropSet {
        object: Expr,
        key: PropKey,
        value: Expr,
        safepoint: Option<SafepointId>,
    },
    ElemSet {
        container: Expr,
        index: Expr,
        value: Expr,
        typed: Option<TypedArrayKind>,
        safepoint: Option<SafepointId>,
    },
    Block {
        label: Option<LabelId>,
        body: Vec<Stmt>,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Option<Vec<Stmt>>,
    },
    Loop {
        label: Option<LabelId>,
        cond: Option<Expr>,
        update: Option<Vec<Stmt>>,
        body: Vec<Stmt>,
    },
    Switch {
        label: Option<LabelId>,
        subject: Expr,
        cases: Vec<SwitchCase>,
        default_body: Option<Vec<Stmt>>,
    },
    Break {
        label: Option<LabelId>,
    },
    Continue {
        label: Option<LabelId>,
    },
    Return {
        value: Option<Expr>,
    },
    Try {
        try_body: Vec<Stmt>,
        catch_local: Option<LocalId>,
        catch_body: Option<Vec<Stmt>>,
        finally_body: Option<Vec<Stmt>>,
    },
    Throw {
        value: Expr,
        safepoint: Option<SafepointId>,
    },
}

fn stmts_fx(stmts: &[Stmt]) -> Effects {
    stmts.iter().fold(Effects::NONE, |acc, s| acc | s.fx)
}

impl Stmt {
    #[must_use]
    pub fn expr(expr: Expr) -> Self {
        let fx = expr.fx;
        Self {
            kind: StmtKind::Expr(expr),
            fx,
        }
    }

    #[must_use]
    pub fn assign_local(local: LocalId, value: Expr) -> Self {
        let fx = Effects::WRITE_LOCAL | value.fx;
        Self {
            kind: StmtKind::AssignLocal { local, value },
            fx,
        }
    }

    #[must_use]
    pub fn assign_global(name: StringId, value: Expr) -> Self {
        let fx = Effects::WRITE_MEM | Effects::CALL | value.fx;
        Self {
            kind: StmtKind::AssignGlobal {
                name,
                value,
                safepoint: None,
            },
            fx,
        }
    }

    #[must_use]
    pub fn assign_upvalue(slot: u32, value: Expr) -> Self {
        let fx = Effects::WRITE_MEM | value.fx;
        Self {
            kind: StmtKind::AssignUpvalue { slot, value },
            fx,
        }
    }

    #[must_use]
    pub fn prop_set(object: Expr, key: PropKey, value: Expr) -> Self {
        let fx = Effects::WRITE_MEM | Effects::CALL | object.fx | key.fx() | value.fx;
        Self {
            kind: StmtKind::PropSet {
                object,
                key,
                value,
                safepoint: None,
            },
            fx,
        }
    }

    #[must_use]
    pub fn elem_set(
        container: Expr,
        index: Expr,
        value: Expr,
        typed: Option<TypedArrayKind>,
    ) -> Self {
        let mut fx = Effects::WRITE_MEM | container.fx | index.fx | value.fx;
        if typed.is_none() {
            fx |= Effects::CALL;
        }
        Self {
            kind: StmtKind::ElemSet {
                container,
                index,
                value,
                typed,
                safepoint: None,
            },
            fx,
        }
    }

    #[must_use]
    pub fn block(label: Option<LabelId>, body: Vec<Self>) -> Self {
        let fx = stmts_fx(&body);
        Self {
            kind: StmtKind::Block { label, body },
            fx,
        }
    }

    #[must_use]
    pub fn if_stmt(cond: Expr, then_body: Vec<Self>, else_body: Option<Vec<Self>>) -> Self {
        let mut fx = cond.fx | stmts_fx(&then_body);
        if let Some(eb) = &else_body {
            fx |= stmts_fx(eb);
        }
        Self {
            kind: StmtKind::If {
                cond,
                then_body,
                else_body,
            },
            fx,
        }
    }

    #[must_use]
    pub fn loop_stmt(
        label: Option<LabelId>,
        cond: Option<Expr>,
        update: Option<Vec<Self>>,
        body: Vec<Self>,
    ) -> Self {
        let mut fx = stmts_fx(&body);
        if let Some(c) = &cond {
            fx |= c.fx;
        }
        if let Some(u) = &update {
            fx |= stmts_fx(u);
        }
        Self {
            kind: StmtKind::Loop {
                label,
                cond,
                update,
                body,
            },
            fx,
        }
    }

    #[must_use]
    pub fn switch_stmt(
        label: Option<LabelId>,
        subject: Expr,
        cases: Vec<SwitchCase>,
        default_body: Option<Vec<Self>>,
    ) -> Self {
        let mut fx = subject.fx;
        for case in &cases {
            fx |= case.test.fx | stmts_fx(&case.body);
        }
        if let Some(def) = &default_body {
            fx |= stmts_fx(def);
        }
        Self {
            kind: StmtKind::Switch {
                label,
                subject,
                cases,
                default_body,
            },
            fx,
        }
    }

    #[must_use]
    pub const fn break_stmt(label: Option<LabelId>) -> Self {
        Self {
            kind: StmtKind::Break { label },
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub const fn continue_stmt(label: Option<LabelId>) -> Self {
        Self {
            kind: StmtKind::Continue { label },
            fx: Effects::NONE,
        }
    }

    #[must_use]
    pub fn return_stmt(value: Option<Expr>) -> Self {
        let fx = value.as_ref().map_or(Effects::NONE, |v| v.fx);
        Self {
            kind: StmtKind::Return { value },
            fx,
        }
    }

    #[must_use]
    pub fn try_stmt(
        try_body: Vec<Self>,
        catch_local: Option<LocalId>,
        catch_body: Option<Vec<Self>>,
        finally_body: Option<Vec<Self>>,
    ) -> Self {
        let mut fx = Effects::CALL | stmts_fx(&try_body);
        if let Some(cb) = &catch_body {
            fx |= stmts_fx(cb);
        }
        if let Some(fb) = &finally_body {
            fx |= stmts_fx(fb);
        }
        Self {
            kind: StmtKind::Try {
                try_body,
                catch_local,
                catch_body,
                finally_body,
            },
            fx,
        }
    }

    #[must_use]
    pub fn throw_stmt(value: Expr) -> Self {
        let fx = Effects::CALL | value.fx;
        Self {
            kind: StmtKind::Throw {
                value,
                safepoint: None,
            },
            fx,
        }
    }
}

// ---- Build-time constant folding ----

fn const_truthiness(expr: &Expr) -> Option<bool> {
    match expr.kind {
        ExprKind::Const(ConstLit::Bool(b)) => Some(b),
        ExprKind::Const(ConstLit::I32(n)) => Some(n != 0),
        ExprKind::Const(ConstLit::U32(n)) => Some(n != 0),
        ExprKind::Const(ConstLit::F64(n)) => Some(n != 0.0 && !n.is_nan()),
        ExprKind::Const(ConstLit::Null | ConstLit::Undefined) => Some(false),
        _ => None,
    }
}

fn fold_binary(op: BinOp, operand_ty: ValType, lhs: &Expr, rhs: &Expr) -> Option<Expr> {
    let (ExprKind::Const(a), ExprKind::Const(b)) = (&lhs.kind, &rhs.kind) else {
        return None;
    };
    match (operand_ty, *a, *b) {
        (ValType::I32, ConstLit::I32(x), ConstLit::I32(y)) => match op {
            BinOp::Add => Some(Expr::const_i32(x.wrapping_add(y))),
            BinOp::Sub => Some(Expr::const_i32(x.wrapping_sub(y))),
            BinOp::Mul => Some(Expr::const_i32(x.wrapping_mul(y))),
            BinOp::Div if y != 0 && !(x == i32::MIN && y == -1) => Some(Expr::const_i32(x / y)),
            BinOp::Rem if y != 0 && !(x == i32::MIN && y == -1) => Some(Expr::const_i32(x % y)),
            BinOp::BitAnd => Some(Expr::const_i32(x & y)),
            BinOp::BitOr => Some(Expr::const_i32(x | y)),
            BinOp::BitXor => Some(Expr::const_i32(x ^ y)),
            BinOp::Shl => Some(Expr::const_i32(x.wrapping_shl((y as u32) & 31))),
            BinOp::Shr => Some(Expr::const_i32(x.wrapping_shr((y as u32) & 31))),
            BinOp::UShr => Some(Expr::const_u32((x as u32).wrapping_shr((y as u32) & 31))),
            BinOp::Eq => Some(Expr::const_i32(i32::from(x == y))),
            BinOp::Ne => Some(Expr::const_i32(i32::from(x != y))),
            BinOp::Lt => Some(Expr::const_i32(i32::from(x < y))),
            BinOp::Le => Some(Expr::const_i32(i32::from(x <= y))),
            BinOp::Gt => Some(Expr::const_i32(i32::from(x > y))),
            BinOp::Ge => Some(Expr::const_i32(i32::from(x >= y))),
            _ => None,
        },
        (ValType::U32, ConstLit::U32(x), ConstLit::U32(y)) => match op {
            BinOp::Add => Some(Expr::const_u32(x.wrapping_add(y))),
            BinOp::Sub => Some(Expr::const_u32(x.wrapping_sub(y))),
            BinOp::Mul => Some(Expr::const_u32(x.wrapping_mul(y))),
            BinOp::Div if y != 0 => Some(Expr::const_u32(x / y)),
            BinOp::Rem if y != 0 => Some(Expr::const_u32(x % y)),
            BinOp::BitAnd => Some(Expr::const_u32(x & y)),
            BinOp::BitOr => Some(Expr::const_u32(x | y)),
            BinOp::BitXor => Some(Expr::const_u32(x ^ y)),
            BinOp::Shl => Some(Expr::const_u32(x.wrapping_shl(y & 31))),
            BinOp::Shr | BinOp::UShr => Some(Expr::const_u32(x.wrapping_shr(y & 31))),
            BinOp::Eq => Some(Expr::const_i32(i32::from(x == y))),
            BinOp::Ne => Some(Expr::const_i32(i32::from(x != y))),
            BinOp::Lt => Some(Expr::const_i32(i32::from(x < y))),
            BinOp::Le => Some(Expr::const_i32(i32::from(x <= y))),
            BinOp::Gt => Some(Expr::const_i32(i32::from(x > y))),
            BinOp::Ge => Some(Expr::const_i32(i32::from(x >= y))),
            _ => None,
        },
        (ValType::F64, ConstLit::F64(x), ConstLit::F64(y)) => match op {
            BinOp::Add => Some(Expr::const_f64(x + y)),
            BinOp::Sub => Some(Expr::const_f64(x - y)),
            BinOp::Mul => Some(Expr::const_f64(x * y)),
            BinOp::Div => Some(Expr::const_f64(x / y)),
            BinOp::Rem => Some(Expr::const_f64(x % y)),
            BinOp::Eq => Some(Expr::const_i32(i32::from(x == y))),
            BinOp::Ne => Some(Expr::const_i32(i32::from(x != y))),
            BinOp::Lt => Some(Expr::const_i32(i32::from(x < y))),
            BinOp::Le => Some(Expr::const_i32(i32::from(x <= y))),
            BinOp::Gt => Some(Expr::const_i32(i32::from(x > y))),
            BinOp::Ge => Some(Expr::const_i32(i32::from(x >= y))),
            _ => None,
        },
        _ => None,
    }
}

fn fold_unary(op: UnOp, result_ty: ValType, arg: &Expr) -> Option<Expr> {
    let ExprKind::Const(lit) = arg.kind else {
        return None;
    };
    match (op, result_ty, lit) {
        (UnOp::Neg, ValType::I32, ConstLit::I32(x)) if x != i32::MIN => {
            Some(Expr::const_i32(-x))
        }
        (UnOp::Neg, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(-x)),
        (UnOp::BitNot, ValType::I32, ConstLit::I32(x)) => Some(Expr::const_i32(!x)),
        (UnOp::BitNot, ValType::U32, ConstLit::U32(x)) => Some(Expr::const_u32(!x)),
        (UnOp::Not, _, _) => const_truthiness(arg).map(|b| Expr::const_i32(i32::from(!b))),
        (UnOp::JsTruthy, _, _) => const_truthiness(arg).map(|b| Expr::const_i32(i32::from(b))),
        (UnOp::Abs, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(x.abs())),
        (UnOp::Floor, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(x.floor())),
        (UnOp::Ceil, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(x.ceil())),
        (UnOp::Trunc, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(x.trunc())),
        (UnOp::Round, ValType::F64, ConstLit::F64(x)) => {
            let r = if x.is_nan() || x.is_infinite() || x == 0.0 || x.abs() >= 4_503_599_627_370_496.0 {
                x
            } else if x < 0.0 && x >= -0.5 {
                -0.0
            } else if x > 0.0 && x < 0.5 {
                0.0
            } else {
                (x + 0.5).floor()
            };
            Some(Expr::const_f64(r))
        }
        (UnOp::Sqrt, ValType::F64, ConstLit::F64(x)) => Some(Expr::const_f64(x.sqrt())),
        _ => None,
    }
}

fn fold_convert(op: ConvertOp, arg: &Expr) -> Option<Expr> {
    let ExprKind::Const(lit) = arg.kind else {
        return None;
    };
    match (op, lit) {
        (ConvertOp::I32ToF64, ConstLit::I32(x)) => Some(Expr::const_f64(f64::from(x))),
        (ConvertOp::U32ToF64, ConstLit::U32(x)) => Some(Expr::const_f64(f64::from(x))),
        (ConvertOp::I32ToU32, ConstLit::I32(x)) => Some(Expr::const_u32(x as u32)),
        (ConvertOp::U32ToI32, ConstLit::U32(x)) => Some(Expr::const_i32(x as i32)),
        (ConvertOp::F64ToI32, ConstLit::F64(x)) => {
            if !x.is_finite() || x == 0.0 {
                Some(Expr::const_i32(0))
            } else {
                let rem = x.trunc().rem_euclid(4_294_967_296.0);
                Some(Expr::const_i32((rem as u32) as i32))
            }
        }
        (ConvertOp::F64ToU32, ConstLit::F64(x)) => {
            if !x.is_finite() || x == 0.0 {
                Some(Expr::const_u32(0))
            } else {
                let rem = x.trunc().rem_euclid(4_294_967_296.0);
                Some(Expr::const_u32(rem as u32))
            }
        }
        _ => None,
    }
}
