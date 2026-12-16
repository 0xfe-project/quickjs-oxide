//! C11 code generation backend (`CBackend: AotBackend`) for Tachyon AOT.
//!
//! Renders a validated `AotModule` into self-contained C11 source that:
//! - Includes `tachyon_abi_v1.h` and enforces `-ffp-contract=off`
//! - Exposes compile-time GC stress macro (`TACHYON_GC_STRESS_INTERVAL`)
//! - Uses function-level C-visible shadow root frames (`TachyonRootFrame`, zero FFI at safepoints)
//! - Emits shared generic property get/set helpers, 12-word direct-mapped (`shape & 3`) loop site ICs,
//!   compile-time `NewObj(keys)` shape guards + constant slot accessors, and fast/slow dual-body
//!   hot loops with hoisted dense Array / TypedArray buffers.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};

use tachyon_frontend::TypedArrayKind;

use crate::backend::AotBackend;
use crate::ir::{
    BinOp, ConstLit, ConvertOp, Expr, ExprKind, LabelId, LocalId, PropKey, SafepointId,
    ShapeDescId, Stmt, StmtKind, StringId, UnOp, ValType,
};
use crate::module::{AotFunction, AotModule, FunctionLowering, SafepointRootPlan};

/// Configuration for `CBackend`.
#[derive(Clone, Debug)]
pub struct CBackendConfig {
    /// Emit a standalone `main()` driver invoking `tachyon_rt_new` / `tachyon_rt_run_main`.
    pub emit_main: bool,
    /// Original JS/TS source (already lowered to JS) embedded for hybrid interpreter fallback.
    pub fallback_js_source: Option<String>,
    /// Compile-time default for `TACHYON_GC_STRESS_INTERVAL` (0 = off).
    pub gc_stress_interval: u32,
}

impl Default for CBackendConfig {
    fn default() -> Self {
        Self {
            emit_main: true,
            fallback_js_source: None,
            gc_stress_interval: 0,
        }
    }
}

/// Output produced by `CBackend::emit`.
#[derive(Clone, Debug)]
pub struct CBackendOutput {
    /// Generated C11 translation unit.
    pub source: String,
    /// Mandatory C compiler flags (always includes `-std=c11` and `-ffp-contract=off`).
    pub required_cflags: Vec<String>,
    /// Number of AOT-compiled functions.
    pub compiled_functions: usize,
    /// Number of functions marked for interpreter fallback.
    pub fallback_functions: usize,
    /// Whether the module entry or any function requires hybrid interpreter fallback.
    pub uses_hybrid_fallback: bool,
}

/// Error returned by `CBackend`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CBackendError {
    pub message: String,
}

impl fmt::Display for CBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CBackendError {}

impl From<fmt::Error> for CBackendError {
    fn from(e: fmt::Error) -> Self {
        Self {
            message: format!("formatting error: {e}"),
        }
    }
}

/// C11 backend implementing `AotBackend`.
#[derive(Clone, Debug, Default)]
pub struct CBackend {
    pub config: CBackendConfig,
}

impl CBackend {
    #[must_use]
    pub fn new(config: CBackendConfig) -> Self {
        Self { config }
    }
}

impl AotBackend for CBackend {
    type Output = CBackendOutput;
    type Error = CBackendError;

    fn name(&self) -> &'static str {
        "c11"
    }

    fn emit(&self, module: &AotModule) -> Result<Self::Output, Self::Error> {
        let mut emitter = CEmitter::new(module, &self.config);
        emitter.emit_module()
    }
}

struct CEmitter<'a> {
    module: &'a AotModule,
    config: &'a CBackendConfig,
    out: String,
    next_tmp: u32,
    next_ic: u32,
    next_lbl: u32,
}

#[derive(Clone, Debug)]
struct FnEmitCtx<'a> {
    func: &'a AotFunction,
    safepoints: &'a [SafepointRootPlan],
    loop_depth: u32,
    /// Locals known to be created by a specific compile-time ShapeDescId.
    known_shapes: HashMap<LocalId, ShapeDescId>,
    /// Active hoisted dense-array or typed-array buffers in a fast-loop body.
    fast_arrays: HashMap<LocalId, FastBufBinding>,
    /// Stack of active catch labels (if inside a `try` block).
    catch_targets: Vec<String>,
    /// Stack of active finally cleanup blocks.
    finally_depth: u32,
    /// Stack of break/continue labels for loops/switches/blocks.
    break_targets: Vec<(Option<LabelId>, String)>,
    continue_targets: Vec<(Option<LabelId>, String)>,
    /// Live JsVal C temporaries currently stored in `_rslots[fixed_root_slots..]`.
    active_temp_roots: Vec<String>,
    /// Mapping from each `ValType::JsVal` local to its fixed slot index in `_rslots`.
    jsval_local_slots: HashMap<LocalId, usize>,
    /// Optional fixed slot in `_rslots` for `_this` when `ExprKind::This` is used.
    this_root_slot: Option<usize>,
    /// Number of fixed shadow root slots (`_this` + all `JsVal` locals).
    fixed_root_slots: usize,
    /// High-water mark of dynamic temporary root slots used in this function.
    max_temp_slots: usize,
    /// C temporary variable names known to hold non-heap boxed values (i32/u32/f64/bool/undef).
    non_heap_temps: HashSet<String>,
}

impl<'a> FnEmitCtx<'a> {
    fn local_expr(&self, lid: LocalId) -> String {
        if let Some(&slot) = self.jsval_local_slots.get(&lid) {
            format!("_rslots[{slot}]")
        } else {
            format!("l{}", lid.0)
        }
    }

    fn needs_temp_root(&self, val: &str) -> bool {
        if val.starts_with("_rslots[")
            || val == "TACHYON_VAL_UNDEFINED"
            || val == "TACHYON_VAL_NULL"
            || val == "TACHYON_VAL_TRUE"
            || val == "TACHYON_VAL_FALSE"
            || self.non_heap_temps.contains(val)
            || self.active_temp_roots.iter().any(|r| r == val)
        {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
struct FastBufBinding {
    ptr_var: String,
    len_var: String,
    typed: Option<TypedArrayKind>,
}

impl<'a> CEmitter<'a> {
    fn new(module: &'a AotModule, config: &'a CBackendConfig) -> Self {
        Self {
            module,
            config,
            out: String::with_capacity(16 * 1024),
            next_tmp: 0,
            next_ic: 0,
            next_lbl: 0,
        }
    }

    fn fresh_tmp(&mut self, prefix: &str) -> String {
        let id = self.next_tmp;
        self.next_tmp += 1;
        format!("_{prefix}_{id}")
    }

    fn fresh_ic(&mut self) -> u32 {
        let id = self.next_ic;
        self.next_ic += 1;
        id
    }

    fn fresh_lbl(&mut self, prefix: &str) -> String {
        let id = self.next_lbl;
        self.next_lbl += 1;
        format!("L_{prefix}_{id}")
    }

    fn emit_module(&mut self) -> Result<CBackendOutput, CBackendError> {
        let mut compiled_functions = 0usize;
        let mut fallback_functions = 0usize;
        for f in &self.module.functions {
            if f.is_compiled() {
                compiled_functions += 1;
            } else {
                fallback_functions += 1;
            }
        }
        let uses_hybrid_fallback = fallback_functions > 0
            || self
                .module
                .entry_function
                .and_then(|id| self.module.functions.get(id.0 as usize))
                .is_some_and(|f| !f.is_compiled());

        self.emit_preamble()?;
        self.emit_string_table()?;
        self.emit_shape_table()?;
        self.emit_forward_decls()?;

        for func in &self.module.functions {
            if func.is_compiled() {
                self.emit_function(func)?;
            }
        }

        if self.config.emit_main {
            self.emit_main_harness(uses_hybrid_fallback)?;
        }

        let mut required_cflags = vec![
            "-std=c11".to_owned(),
            "-ffp-contract=off".to_owned(),
            "-fno-math-errno".to_owned(),
        ];
        if self.config.gc_stress_interval > 0 {
            required_cflags.push(format!(
                "-DTACHYON_GC_STRESS_INTERVAL={}U",
                self.config.gc_stress_interval
            ));
        }

        Ok(CBackendOutput {
            source: std::mem::take(&mut self.out),
            required_cflags,
            compiled_functions,
            fallback_functions,
            uses_hybrid_fallback,
        })
    }

    fn emit_preamble(&mut self) -> Result<(), CBackendError> {
        writeln!(self.out, "/* Auto-generated by Tachyon AOT CBackend (C11) */")?;
        writeln!(self.out, "#include <math.h>")?;
        writeln!(self.out, "#include <stdbool.h>")?;
        writeln!(self.out, "#include <stddef.h>")?;
        writeln!(self.out, "#include <stdint.h>")?;
        writeln!(self.out, "#include <stdio.h>")?;
        writeln!(self.out, "#include <string.h>")?;
        writeln!(self.out, "#include \"tachyon_abi_v1.h\"\n")?;

        writeln!(self.out, "#ifndef TACHYON_GC_STRESS_INTERVAL")?;
        writeln!(self.out, "#define TACHYON_GC_STRESS_INTERVAL {}U", self.config.gc_stress_interval)?;
        writeln!(self.out, "#endif\n")?;

        // Fast inline NaN-boxing & JS numeric helpers matching tachyon_core::Value
        self.out.push_str(r#"
#if defined(__GNUC__) || defined(__clang__)
#define TACHYON_ALWAYS_INLINE static inline __attribute__((always_inline))
#define TACHYON_COLD_NOINLINE static __attribute__((noinline, cold))
#else
#define TACHYON_ALWAYS_INLINE static inline
#define TACHYON_COLD_NOINLINE static
#endif

#define TACHYON_BOXED_MIN    0xFFF9000000000000ULL
#define TACHYON_TAG_INT32    0xFFF9000000000000ULL
#define TACHYON_CANON_NAN    0x7FF8000000000000ULL

static inline TachyonAbiStatus_t tachyon_call_cached(void *cx, uint64_t fn, uint64_t self,
    const uint64_t *args, size_t argc, uint64_t *out) {
    const struct TachyonClosureSlot *slots = tachyon_heap_view(cx)->closures;
    if (slots && (fn >> 48) == 0xFFFBULL) {
        const struct TachyonClosureSlot *hit = &slots[fn & 2047U];
        if (__builtin_expect(hit->id == (uint32_t)fn, 1)) {
            uint32_t prev = tachyon_swap_env_raw(cx, hit->env);
            TachyonAbiStatus_t st = hit->entry(cx, self, args, argc, out);
            tachyon_swap_env_raw(cx, prev);
            return st;
        }
    }
    return tachyon_call(cx, fn, self, args, argc, out);
}

static inline double tachyon_raw_double(uint64_t bits) {
    double value;
    memcpy(&value, &bits, sizeof(value));
    return value;
}

static inline uint64_t tachyon_box_f64(double v) {
    uint64_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    if (bits >= TACHYON_BOXED_MIN) {
        return TACHYON_CANON_NAN;
    }
    return bits;
}

static inline uint64_t tachyon_box_i32(int32_t v) {
    return TACHYON_TAG_INT32 | (uint64_t)(uint32_t)v;
}

static inline uint64_t tachyon_box_u32(uint32_t v) {
    if (v <= 0x7FFFFFFFU) {
        return TACHYON_TAG_INT32 | (uint64_t)v;
    }
    return tachyon_box_f64((double)v);
}

static inline uint64_t tachyon_box_bool(int32_t b) {
    return b ? TACHYON_VAL_TRUE : TACHYON_VAL_FALSE;
}

static inline int32_t tachyon_to_i32(double d) {
    if (!isfinite(d) || d == 0.0) return 0;
    double t = trunc(d);
    double m = fmod(t, 4294967296.0);
    if (m < 0.0) m += 4294967296.0;
    uint32_t u = (uint32_t)m;
    return (int32_t)u;
}

static inline uint32_t tachyon_to_u32(double d) {
    return (uint32_t)tachyon_to_i32(d);
}

static inline double tachyon_js_round(double x) {
    if (isnan(x) || isinf(x) || x == 0.0 || fabs(x) >= 4503599627370496.0) return x;
    if (x < 0.0 && x >= -0.5) return -0.0;
    if (x > 0.0 && x < 0.5) return 0.0;
    return floor(x + 0.5);
}

static inline double tachyon_fmod_fast(double a, double b) {
    if (__builtin_expect(a >= 0.0 && b > 0.0 && a < 9007199254740992.0 && b < 9007199254740992.0, 1)) {
        int64_t ia = (int64_t)a;
        int64_t ib = (int64_t)b;
        if (__builtin_expect((double)ia == a && (double)ib == b, 1)) {
            return (double)(ia % ib);
        }
    }
    return fmod(a, b);
}

static inline bool tachyon_add_num_fast(uint64_t lhs, uint64_t rhs, uint64_t *out) {
    double a, b;
    if (lhs < TACHYON_BOXED_MIN) {
        memcpy(&a, &lhs, sizeof(a));
    } else if ((lhs >> 48) == 0xFFF9ULL) {
        a = (double)(int32_t)(uint32_t)lhs;
    } else {
        return false;
    }
    if (rhs < TACHYON_BOXED_MIN) {
        memcpy(&b, &rhs, sizeof(b));
    } else if ((rhs >> 48) == 0xFFF9ULL) {
        b = (double)(int32_t)(uint32_t)rhs;
    } else {
        return false;
    }
    *out = tachyon_box_f64(a + b);
    return true;
}

static inline bool tachyon_cmp_num_fast(TachyonAbiCmpOp_t op, uint64_t lhs, uint64_t rhs, bool *out) {
    if (__builtin_expect((lhs >> 48) == 0xFFF9ULL && (rhs >> 48) == 0xFFF9ULL, 0)) {
        int32_t a = (int32_t)(uint32_t)lhs;
        int32_t b = (int32_t)(uint32_t)rhs;
        switch (op) {
            case TACHYON_ABI_CMP_OP_LT:  *out = a < b; return true;
            case TACHYON_ABI_CMP_OP_LTE: *out = a <= b; return true;
            case TACHYON_ABI_CMP_OP_GT:  *out = a > b; return true;
            case TACHYON_ABI_CMP_OP_GTE: *out = a >= b; return true;
            default: return false;
        }
    }
    double a, b;
    if (lhs < TACHYON_BOXED_MIN) {
        memcpy(&a, &lhs, sizeof(a));
    } else if ((lhs >> 48) == 0xFFF9ULL) {
        a = (double)(int32_t)(uint32_t)lhs;
    } else {
        return false;
    }
    if (rhs < TACHYON_BOXED_MIN) {
        memcpy(&b, &rhs, sizeof(b));
    } else if ((rhs >> 48) == 0xFFF9ULL) {
        b = (double)(int32_t)(uint32_t)rhs;
    } else {
        return false;
    }
    switch (op) {
        case TACHYON_ABI_CMP_OP_LT:  *out = a < b; return true;
        case TACHYON_ABI_CMP_OP_LTE: *out = a <= b; return true;
        case TACHYON_ABI_CMP_OP_GT:  *out = a > b; return true;
        case TACHYON_ABI_CMP_OP_GTE: *out = a >= b; return true;
        default: return false;
    }
}

static inline bool tachyon_eq_num_fast(uint64_t lhs, uint64_t rhs, bool *out) {
    if (lhs == rhs && lhs >= TACHYON_BOXED_MIN) {
        *out = true;
        return true;
    }
    double a, b;
    if (lhs < TACHYON_BOXED_MIN) {
        memcpy(&a, &lhs, sizeof(a));
    } else if ((lhs >> 48) == 0xFFF9ULL) {
        a = (double)(int32_t)(uint32_t)lhs;
    } else {
        return false;
    }
    if (rhs < TACHYON_BOXED_MIN) {
        memcpy(&b, &rhs, sizeof(b));
    } else if ((rhs >> 48) == 0xFFF9ULL) {
        b = (double)(int32_t)(uint32_t)rhs;
    } else {
        return false;
    }
    *out = (a == b);
    return true;
}

static inline int32_t tachyon_unbox_i32_fast(void *cx, uint64_t v, TachyonAbiStatus_t *st) {
    if ((v >> 48) == 0xFFF9ULL) {
        return (int32_t)(uint32_t)v;
    }
    if (v < TACHYON_BOXED_MIN) {
        double d = 0.0;
        memcpy(&d, &v, sizeof(d));
        return tachyon_to_i32(d);
    }
    double d = 0.0;
    *st = tachyon_to_number(cx, v, &d);
    return tachyon_to_i32(d);
}

static inline bool tachyon_try_unbox_f64(uint64_t v, double *out) {
    if (__builtin_expect(v < TACHYON_BOXED_MIN, 1)) {
        memcpy(out, &v, sizeof(double));
        return true;
    }
    if ((v >> 48) == 0xFFF9ULL) {
        *out = (double)(int32_t)(uint32_t)v;
        return true;
    }
    return false;
}

static inline double tachyon_unbox_f64_fast(void *cx, uint64_t v, TachyonAbiStatus_t *st) {
    if (v < TACHYON_BOXED_MIN) {
        double d = 0.0;
        memcpy(&d, &v, sizeof(d));
        return d;
    }
    if ((v >> 48) == 0xFFF9ULL) {
        return (double)(int32_t)(uint32_t)v;
    }
    double d = 0.0;
    *st = tachyon_to_number(cx, v, &d);
    return d;
}

static inline int32_t tachyon_truthy_fast(void *cx, uint64_t v) {
    if (v == TACHYON_VAL_FALSE || v == TACHYON_VAL_UNDEFINED || v == TACHYON_VAL_NULL) return 0;
    if (v == TACHYON_VAL_TRUE) return 1;
    if ((v >> 48) == 0xFFF9ULL) return ((uint32_t)v) != 0;
    if (v < TACHYON_BOXED_MIN) {
        double d = 0.0;
        memcpy(&d, &v, sizeof(d));
        return (d != 0.0 && !isnan(d)) ? 1 : 0;
    }
    return tachyon_to_boolean(cx, v) ? 1 : 0;
}

/* Direct-mapped (shape & 3) inline cache for property get/set with GC shape-epoch guard. */
typedef struct TachyonPropIC {
    uint32_t epoch;
    uint32_t _pad;
    uint32_t shapes[4];
    uint32_t slots[4];
} TachyonPropIC;

#define TACHYON_PROP_IC_INIT { 0U, 0U, { TACHYON_SHAPE_NONE, TACHYON_SHAPE_NONE, TACHYON_SHAPE_NONE, TACHYON_SHAPE_NONE }, { 0, 0, 0, 0 } }

TACHYON_ALWAYS_INLINE bool tachyon_known_slot_get(
    const void *cx,
    uint64_t obj,
    uint32_t cached_shape,
    uint32_t cached_epoch,
    uint32_t slot,
    uint64_t *out_val)
{
    if (__builtin_expect((obj >> 48) == 0xFFFBULL, 1)) {
        const TachyonHeapView *hv = tachyon_heap_view(cx);
        uint32_t oid = (uint32_t)obj;
        if (__builtin_expect(cached_epoch != 0U && cached_epoch == hv->shape_epoch && oid < hv->objects_len, 1)) {
            const TachyonObjHeader *hdr = &hv->objects_ptr[oid];
            if (__builtin_expect(hdr->shape == cached_shape && hdr->slots_log != 0xFFU && slot < (1U << hdr->slots_log), 1)) {
                *out_val = hv->values_ptr[hdr->slots_start + slot];
                return true;
            }
        }
    }
    return false;
}

TACHYON_ALWAYS_INLINE bool tachyon_known_slot_set(
    const void *cx,
    uint64_t obj,
    uint32_t cached_shape,
    uint32_t cached_epoch,
    uint32_t slot,
    uint64_t val)
{
    if (__builtin_expect((obj >> 48) == 0xFFFBULL, 1)) {
        const TachyonHeapView *hv = tachyon_heap_view(cx);
        uint32_t oid = (uint32_t)obj;
        if (__builtin_expect(cached_epoch != 0U && cached_epoch == hv->shape_epoch && oid < hv->objects_len, 1)) {
            const TachyonObjHeader *hdr = &hv->objects_ptr[oid];
            if (__builtin_expect(hdr->shape == cached_shape && hdr->slots_log != 0xFFU && slot < (1U << hdr->slots_log), 1)) {
                hv->values_ptr[hdr->slots_start + slot] = val;
                return true;
            }
        }
    }
    return false;
}

/* Cold slow-path property get dispatch (called only on IC miss). */
TACHYON_COLD_NOINLINE TachyonAbiStatus_t tachyon_prop_get_slow(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    TachyonPropIC *ic,
    uint64_t *out_val)
{
    uint32_t new_shape = TACHYON_SHAPE_NONE;
    uint32_t new_slot = 0;
    TachyonAbiStatus_t st = tachyon_prop_ic_get(cx, obj, key, &new_shape, &new_slot, out_val);
    if (st == TACHYON_ABI_STATUS_OK && new_shape != TACHYON_SHAPE_NONE) {
        uint32_t cur_epoch = tachyon_heap_view(cx)->shape_epoch;
        if (ic->epoch != cur_epoch) {
            ic->shapes[0] = TACHYON_SHAPE_NONE;
            ic->shapes[1] = TACHYON_SHAPE_NONE;
            ic->shapes[2] = TACHYON_SHAPE_NONE;
            ic->shapes[3] = TACHYON_SHAPE_NONE;
            ic->epoch = cur_epoch;
        }
        uint32_t idx = new_shape & 3U;
        ic->shapes[idx] = new_shape;
        ic->slots[idx] = new_slot;
    }
    return st;
}

/* Cold slow-path property set dispatch (called only on IC miss). */
TACHYON_COLD_NOINLINE TachyonAbiStatus_t tachyon_prop_set_slow(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    uint64_t val,
    TachyonPropIC *ic)
{
    uint32_t new_shape = TACHYON_SHAPE_NONE;
    uint32_t new_slot = 0;
    TachyonAbiStatus_t st = tachyon_prop_ic_set(cx, obj, key, val, &new_shape, &new_slot);
    if (st == TACHYON_ABI_STATUS_OK && new_shape != TACHYON_SHAPE_NONE) {
        uint32_t cur_epoch = tachyon_heap_view(cx)->shape_epoch;
        if (ic->epoch != cur_epoch) {
            ic->shapes[0] = TACHYON_SHAPE_NONE;
            ic->shapes[1] = TACHYON_SHAPE_NONE;
            ic->shapes[2] = TACHYON_SHAPE_NONE;
            ic->shapes[3] = TACHYON_SHAPE_NONE;
            ic->epoch = cur_epoch;
        }
        uint32_t idx = new_shape & 3U;
        ic->shapes[idx] = new_shape;
        ic->slots[idx] = new_slot;
    }
    return st;
}

/* Zero-FFI inline IC fast path for property get. */
TACHYON_ALWAYS_INLINE TachyonAbiStatus_t tachyon_prop_get_inline(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    TachyonPropIC *ic,
    uint64_t *out_val)
{
    if (__builtin_expect((obj >> 48) == 0xFFFBULL, 1)) {
        const TachyonHeapView *hv = tachyon_heap_view(cx);
        uint32_t oid = (uint32_t)obj;
        if (__builtin_expect(ic->epoch == hv->shape_epoch && oid < hv->objects_len, 1)) {
            const TachyonObjHeader *hdr = &hv->objects_ptr[oid];
            uint32_t sh = hdr->shape;
            uint32_t idx = sh & 3U;
            if (__builtin_expect(ic->shapes[idx] == sh, 1)) {
                uint32_t slot = ic->slots[idx];
                if (__builtin_expect(hdr->slots_log != 0xFFU && slot < (1U << hdr->slots_log), 1)) {
                    *out_val = hv->values_ptr[hdr->slots_start + slot];
                    return TACHYON_ABI_STATUS_OK;
                }
            }
        }
    }
    return tachyon_prop_get_slow(cx, obj, key, ic, out_val);
}

/* Zero-FFI inline IC fast path for property set. */
TACHYON_ALWAYS_INLINE TachyonAbiStatus_t tachyon_prop_set_inline(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    uint64_t val,
    TachyonPropIC *ic)
{
    if (__builtin_expect((obj >> 48) == 0xFFFBULL, 1)) {
        const TachyonHeapView *hv = tachyon_heap_view(cx);
        uint32_t oid = (uint32_t)obj;
        if (__builtin_expect(ic->epoch == hv->shape_epoch && oid < hv->objects_len, 1)) {
            const TachyonObjHeader *hdr = &hv->objects_ptr[oid];
            uint32_t sh = hdr->shape;
            uint32_t idx = sh & 3U;
            if (__builtin_expect(ic->shapes[idx] == sh, 1)) {
                uint32_t slot = ic->slots[idx];
                if (__builtin_expect(hdr->slots_log != 0xFFU && slot < (1U << hdr->slots_log), 1)) {
                    hv->values_ptr[hdr->slots_start + slot] = val;
                    return TACHYON_ABI_STATUS_OK;
                }
            }
        }
    }
    return tachyon_prop_set_slow(cx, obj, key, val, ic);
}

TACHYON_ALWAYS_INLINE TachyonAbiStatus_t tachyon_prop_get_shared(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    TachyonPropIC *ic,
    uint64_t *out_val)
{
    return tachyon_prop_get_inline(cx, obj, key, ic, out_val);
}

TACHYON_ALWAYS_INLINE TachyonAbiStatus_t tachyon_prop_set_shared(
    void *cx,
    uint64_t obj,
    TachyonAbiStr_t key,
    uint64_t val,
    TachyonPropIC *ic)
{
    return tachyon_prop_set_inline(cx, obj, key, val, ic);
}

TACHYON_ALWAYS_INLINE int32_t tachyon_index_or_neg(double d) {
    return d >= 0.0 && d < 2147483648.0 ? (int32_t)d : -1;
}

TACHYON_ALWAYS_INLINE bool tachyon_val_to_u32_index(uint64_t key, uint32_t *out_idx) {
    if ((key >> 48) == 0xFFF9ULL) {
        int32_t i = (int32_t)(uint32_t)key;
        if (__builtin_expect(i >= 0, 1)) {
            *out_idx = (uint32_t)i;
            return true;
        }
        return false;
    }
    if (__builtin_expect(key < TACHYON_BOXED_MIN, 1)) {
        double d = 0.0;
        memcpy(&d, &key, sizeof(d));
        // Keep the common signed conversion; never cast NaN or out-of-range doubles.
        if (!(d >= 0.0 && d < 2147483648.0)) return false;
        uint32_t u = (uint32_t)(int32_t)d;
        if (__builtin_expect((double)u == d, 1)) {
            *out_idx = u;
            return true;
        }
    }
    return false;
}

TACHYON_ALWAYS_INLINE bool tachyon_computed_get_fast(
    const void *cx,
    uint64_t obj,
    uint64_t key,
    uint64_t *out_val)
{
    uint32_t idx = 0;
    if (__builtin_expect(tachyon_val_to_u32_index(key, &idx), 1)) {
        return tachyon_elem_get_fast(cx, obj, idx, out_val);
    }
    return false;
}

TACHYON_ALWAYS_INLINE bool tachyon_computed_set_fast(
    const void *cx,
    uint64_t obj,
    uint64_t key,
    uint64_t val)
{
    uint32_t idx = 0;
    if (__builtin_expect(tachyon_val_to_u32_index(key, &idx), 1)) {
        return tachyon_elem_set_fast(cx, obj, idx, val);
    }
    return false;
}
"#);
        Ok(())
    }

    fn emit_string_table(&mut self) -> Result<(), CBackendError> {
        writeln!(self.out, "\n/* Interned string table */")?;
        for (i, s) in self.module.strings.iter().enumerate() {
            let escaped = escape_c_bytes(s.as_bytes());
            writeln!(
                self.out,
                "static const uint8_t tachyon_str_bytes_{i}[] = \"{escaped}\";"
            )?;
            writeln!(
                self.out,
                "static const TachyonAbiStr_t tachyon_str_{i} = {{ tachyon_str_bytes_{i}, {}U }};",
                s.len()
            )?;
            writeln!(self.out, "static uint64_t tachyon_sval_{i} = TACHYON_VAL_UNDEFINED;")?;
            writeln!(self.out, "static const void *tachyon_sval_hv_{i} = NULL;")?;
        }
        Ok(())
    }

    fn emit_shape_table(&mut self) -> Result<(), CBackendError> {
        if self.module.shapes.is_empty() {
            return Ok(());
        }
        writeln!(self.out, "\n/* Compile-time NewObj(keys) shape descriptors & cached runtime ShapeIds */")?;
        for (i, shape) in self.module.shapes.iter().enumerate() {
            if shape.keys.is_empty() {
                writeln!(self.out, "static const TachyonAbiStr_t *tachyon_shape_keys_{i} = NULL;")?;
            } else {
                write!(self.out, "static const TachyonAbiStr_t tachyon_shape_keys_{i}[{}] = {{ ", shape.keys.len())?;
                for (k_idx, sid) in shape.keys.iter().enumerate() {
                    if k_idx > 0 {
                        write!(self.out, ", ")?;
                    }
                    write!(self.out, "tachyon_str_{}", sid.0)?;
                }
                writeln!(self.out, " }};")?;
            }
            writeln!(self.out, "static uint32_t tachyon_shape_cache_{i} = TACHYON_SHAPE_NONE;")?;
            writeln!(self.out, "static uint32_t tachyon_shape_epoch_{i} = 0U;")?;
        }
        Ok(())
    }

    fn emit_forward_decls(&mut self) -> Result<(), CBackendError> {
        writeln!(self.out, "\n/* Forward declarations */")?;
        for f in &self.module.functions {
            if !f.is_compiled() {
                continue;
            }
            // Direct C entry (unboxed params/return when typed)
            write!(self.out, "static TachyonAbiStatus_t tachyon_fn_{}(void *cx, uint64_t _this", f.id.0)?;
            for p in &f.params {
                let decl = &f.locals[p.0 as usize];
                write!(self.out, ", {} l{}", c_type(decl.ty), decl.id.0)?;
            }
            if f.return_type != ValType::None {
                write!(self.out, ", {} *_out", c_type(f.return_type))?;
            }
            writeln!(self.out, ");")?;
            // Unified ABI entry wrapper for hybrid interpreter <-> AOT dispatch & closures
            writeln!(
                self.out,
                "static TachyonAbiStatus_t tachyon_entry_{}(void *cx, uint64_t this_val, uint64_t const *args_ptr, size_t argc, uint64_t *out_val);",
                f.id.0
            )?;
        }
        Ok(())
    }

    fn emit_function(&mut self, func: &'a AotFunction) -> Result<(), CBackendError> {
        let FunctionLowering::Compiled { body, safepoints } = &func.lowering else {
            return Ok(());
        };

        // Assign fixed shadow-root slots to `_this` (if referenced) and all `ValType::JsVal` locals.
        let mut jsval_local_slots: HashMap<LocalId, usize> = HashMap::new();
        let mut fixed_root_slots = 0usize;
        let this_root_slot = if stmts_use_this(body) {
            let s = fixed_root_slots;
            fixed_root_slots += 1;
            Some(s)
        } else {
            None
        };
        for loc in &func.locals {
            if loc.ty == ValType::JsVal {
                jsval_local_slots.insert(loc.id, fixed_root_slots);
                fixed_root_slots += 1;
            }
        }

        writeln!(self.out, "\n/* Function fn{} ({}) */", func.id.0, func.name.as_deref().unwrap_or("<anon>"))?;
        write!(self.out, "static TachyonAbiStatus_t tachyon_fn_{}(void *cx, uint64_t _this", func.id.0)?;
        for p in &func.params {
            let decl = &func.locals[p.0 as usize];
            if decl.ty == ValType::JsVal {
                write!(self.out, ", {} _p_l{}", c_type(decl.ty), decl.id.0)?;
            } else {
                write!(self.out, ", {} l{}", c_type(decl.ty), decl.id.0)?;
            }
        }
        if func.return_type != ValType::None {
            write!(self.out, ", {} *_out", c_type(func.return_type))?;
        }
        writeln!(self.out, ") {{")?;
        writeln!(self.out, "    (void)cx; (void)_this;")?;
        writeln!(self.out, "    TachyonAbiStatus_t _st = TACHYON_ABI_STATUS_OK;")?;

        // Declare non-param scalar locals with safe initial values (JsVal locals live in _rslots[])
        for loc in &func.locals {
            if !loc.is_param && loc.ty != ValType::JsVal {
                writeln!(
                    self.out,
                    "    {} l{} = {};",
                    c_type(loc.ty),
                    loc.id.0,
                    c_zero(loc.ty)
                )?;
            }
        }
        if func.return_type != ValType::None {
            writeln!(
                self.out,
                "    {} _ret_val = {};",
                c_type(func.return_type),
                c_zero(func.return_type)
            )?;
        }

        let mut ctx = FnEmitCtx {
            func,
            safepoints,
            loop_depth: 0,
            known_shapes: HashMap::new(),
            fast_arrays: HashMap::new(),
            catch_targets: Vec::new(),
            finally_depth: 0,
            break_targets: Vec::new(),
            continue_targets: Vec::new(),
            active_temp_roots: Vec::new(),
            jsval_local_slots,
            this_root_slot,
            fixed_root_slots,
            max_temp_slots: 0,
            non_heap_temps: HashSet::new(),
        };

        // Buffer function body so we know exact `max_temp_slots` before emitting `_rslots[N]`.
        let saved_out = std::mem::replace(&mut self.out, String::with_capacity(2048));
        let body_res = (|| -> Result<(), CBackendError> {
            for stmt in body {
                self.emit_stmt(&mut ctx, stmt, 1)?;
            }
            Ok(())
        })();
        let body_buf = std::mem::replace(&mut self.out, saved_out);
        body_res?;

        let total_root_slots = ctx.fixed_root_slots + ctx.max_temp_slots;
        if total_root_slots > 0 {
            writeln!(self.out, "    uint64_t _rslots[{total_root_slots}];")?;
            writeln!(
                self.out,
                "    for (uint32_t _ri = 0U; _ri < {total_root_slots}U; _ri++) _rslots[_ri] = TACHYON_VAL_UNDEFINED;"
            )?;
            if let Some(tslot) = ctx.this_root_slot {
                writeln!(self.out, "    _rslots[{tslot}] = _this;")?;
            }
            for p in &func.params {
                if let Some(&slot) = ctx.jsval_local_slots.get(p) {
                    writeln!(self.out, "    _rslots[{slot}] = _p_l{};", p.0)?;
                }
            }
            writeln!(self.out, "    TachyonRootFrame _rframe;")?;
            writeln!(
                self.out,
                "    tachyon_shadow_push(cx, &_rframe, _rslots, {}U);",
                ctx.fixed_root_slots
            )?;
        }

        self.out.push_str(&body_buf);

        writeln!(self.out, "    goto L_fn_ret;")?;
        writeln!(self.out, "L_fn_ret:")?;
        if total_root_slots > 0 {
            writeln!(self.out, "    tachyon_shadow_pop(cx, &_rframe);")?;
        }
        if func.return_type != ValType::None {
            writeln!(self.out, "    if (_out) *_out = _ret_val;")?;
        }
        writeln!(self.out, "    return TACHYON_ABI_STATUS_OK;")?;
        writeln!(self.out, "L_fn_err:")?;
        if total_root_slots > 0 {
            writeln!(self.out, "    tachyon_shadow_pop(cx, &_rframe);")?;
        }
        writeln!(self.out, "    return _st;")?;
        writeln!(self.out, "}}")?;

        // Emit unified tachyon_aot_entry_fn wrapper
        writeln!(
            self.out,
            "static TachyonAbiStatus_t tachyon_entry_{}(void *cx, uint64_t this_val, uint64_t const *args_ptr, size_t argc, uint64_t *out_val) {{",
            func.id.0
        )?;
        writeln!(self.out, "    (void)cx; (void)this_val; (void)args_ptr; (void)argc;")?;
        writeln!(self.out, "    TachyonAbiStatus_t _st = TACHYON_ABI_STATUS_OK;")?;
        for (idx, p) in func.params.iter().enumerate() {
            let decl = &func.locals[p.0 as usize];
            writeln!(
                self.out,
                "    uint64_t _raw_p{idx} = ({idx}U < argc && args_ptr != NULL) ? args_ptr[{idx}U] : TACHYON_VAL_UNDEFINED;"
            )?;
            match decl.ty {
                ValType::JsVal => writeln!(self.out, "    uint64_t _p{idx} = _raw_p{idx};")?,
                ValType::I32 => {
                    writeln!(self.out, "    int32_t _p{idx} = tachyon_unbox_i32_fast(cx, _raw_p{idx}, &_st);")?;
                    writeln!(self.out, "    if (_st != TACHYON_ABI_STATUS_OK) return _st;")?;
                }
                ValType::U32 => {
                    writeln!(self.out, "    uint32_t _p{idx} = (uint32_t)tachyon_unbox_i32_fast(cx, _raw_p{idx}, &_st);")?;
                    writeln!(self.out, "    if (_st != TACHYON_ABI_STATUS_OK) return _st;")?;
                }
                ValType::F64 => {
                    writeln!(self.out, "    double _p{idx} = tachyon_unbox_f64_fast(cx, _raw_p{idx}, &_st);")?;
                    writeln!(self.out, "    if (_st != TACHYON_ABI_STATUS_OK) return _st;")?;
                }
                ValType::Ptr => writeln!(self.out, "    void *_p{idx} = (void *)(uintptr_t)_raw_p{idx};")?,
                ValType::None => {}
            }
        }
        if func.return_type != ValType::None {
            writeln!(
                self.out,
                "    {} _res = {};",
                c_type(func.return_type),
                c_zero(func.return_type)
            )?;
        }
        write!(self.out, "    _st = tachyon_fn_{}(cx, this_val", func.id.0)?;
        for idx in 0..func.params.len() {
            write!(self.out, ", _p{idx}")?;
        }
        if func.return_type != ValType::None {
            write!(self.out, ", &_res")?;
        }
        writeln!(self.out, ");")?;
        writeln!(self.out, "    if (_st != TACHYON_ABI_STATUS_OK) return _st;")?;
        writeln!(self.out, "    if (out_val) {{")?;
        match func.return_type {
            ValType::None => writeln!(self.out, "        *out_val = TACHYON_VAL_UNDEFINED;")?,
            ValType::I32 => writeln!(self.out, "        *out_val = tachyon_box_i32(_res);")?,
            ValType::U32 => writeln!(self.out, "        *out_val = tachyon_box_u32(_res);")?,
            ValType::F64 => writeln!(self.out, "        *out_val = tachyon_box_f64(_res);")?,
            ValType::JsVal => writeln!(self.out, "        *out_val = _res;")?,
            ValType::Ptr => writeln!(self.out, "        *out_val = (uint64_t)(uintptr_t)_res;")?,
        }
        writeln!(self.out, "    }}")?;
        writeln!(self.out, "    return TACHYON_ABI_STATUS_OK;")?;
        writeln!(self.out, "}}")?;
        Ok(())
    }

    fn emit_refresh_fast_arrays(&mut self, ctx: &FnEmitCtx<'_>, indent: usize) -> Result<(), CBackendError> {
        if ctx.fast_arrays.is_empty() {
            return Ok(());
        }
        let pad = "    ".repeat(indent);
        for (lid, fb) in &ctx.fast_arrays {
            let lexpr = ctx.local_expr(*lid);
            match fb.typed {
                None => writeln!(
                    self.out,
                    "{pad}if (!tachyon_array_fast_buf(cx, {lexpr}, &{}, &{})) {{ {} = NULL; {} = 0U; }}",
                    fb.ptr_var, fb.len_var, fb.ptr_var, fb.len_var
                )?,
                Some(_) => writeln!(
                    self.out,
                    "{pad}if (!tachyon_ta_fast_buf(cx, {lexpr}, &{}, &{})) {{ {} = NULL; {} = 0U; }}",
                    fb.ptr_var, fb.len_var, fb.ptr_var, fb.len_var
                )?,
            }
        }
        Ok(())
    }

    fn emit_err_jump(&mut self, ctx: &FnEmitCtx<'_>, indent: usize) -> Result<(), CBackendError> {
        let pad = "    ".repeat(indent);
        if let Some(target) = ctx.catch_targets.last() {
            writeln!(self.out, "{pad}if (_st != TACHYON_ABI_STATUS_OK) goto {target};")?;
        } else {
            writeln!(self.out, "{pad}if (_st != TACHYON_ABI_STATUS_OK) goto L_fn_err;")?;
        }
        Ok(())
    }

    fn push_temp_root(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        val: &str,
        indent: usize,
    ) -> Result<(), CBackendError> {
        if !ctx.needs_temp_root(val) {
            return Ok(());
        }
        let pad = "    ".repeat(indent);
        let slot = ctx.fixed_root_slots + ctx.active_temp_roots.len();
        ctx.active_temp_roots.push(val.to_owned());
        ctx.max_temp_slots = ctx.max_temp_slots.max(ctx.active_temp_roots.len());
        writeln!(self.out, "{pad}_rslots[{slot}] = {val};")?;
        writeln!(self.out, "{pad}_rframe.count = {}U;", slot + 1)?;
        Ok(())
    }

    fn restore_temp_roots(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        saved_len: usize,
        indent: usize,
    ) -> Result<(), CBackendError> {
        if ctx.active_temp_roots.len() > saved_len {
            ctx.active_temp_roots.truncate(saved_len);
            let pad = "    ".repeat(indent);
            writeln!(
                self.out,
                "{pad}_rframe.count = {}U;",
                ctx.fixed_root_slots + saved_len
            )?;
        }
        Ok(())
    }

    /// Ensures any non-local, potentially-heap temporary `JsVal`s in `extra_roots`
    /// are stored in the function's shadow root frame across the safepoint (zero FFI).
    fn emit_root_enter(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        _sp: Option<SafepointId>,
        extra_roots: &[String],
        indent: usize,
    ) -> Result<usize, CBackendError> {
        let saved = ctx.active_temp_roots.len();
        let pad = "    ".repeat(indent);
        for r in extra_roots {
            if !ctx.needs_temp_root(r) {
                continue;
            }
            let slot = ctx.fixed_root_slots + ctx.active_temp_roots.len();
            ctx.active_temp_roots.push(r.clone());
            ctx.max_temp_slots = ctx.max_temp_slots.max(ctx.active_temp_roots.len());
            writeln!(self.out, "{pad}_rslots[{slot}] = {r};")?;
        }
        if ctx.active_temp_roots.len() > saved {
            writeln!(
                self.out,
                "{pad}_rframe.count = {}U;",
                ctx.fixed_root_slots + ctx.active_temp_roots.len()
            )?;
        }
        Ok(saved)
    }

    fn emit_root_exit(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        saved: usize,
        indent: usize,
    ) -> Result<(), CBackendError> {
        self.restore_temp_roots(ctx, saved, indent)
    }

    // Only speculate on pure local loads and dense reads at the same index.
    // A failed guard has no observable effects; the full JS expression follows.
    fn dense_number(
        ctx: &FnEmitCtx<'_>, expr: &Expr, index: LocalId, idx: &str,
        guards: &mut Vec<String>,
    ) -> Option<String> {
        let bits = match &expr.kind {
            ExprKind::Local(id) if expr.ty == ValType::JsVal => ctx.local_expr(*id),
            ExprKind::ElemGet { container, index: key, typed: None, .. }
                if matches!(key.kind, ExprKind::Local(id) if id == index) => {
                let ExprKind::Local(id) = container.kind else { return None };
                let buf = ctx.fast_arrays.get(&id)?;
                if buf.typed.is_some() { return None; }
                guards.push(format!("(uint32_t){idx} < {}", buf.len_var));
                format!("{}[(uint32_t){idx}]", buf.ptr_var)
            }
            ExprKind::Unary { op: UnOp::JsToNumber, arg, .. }
            | ExprKind::Convert { op: ConvertOp::BoxF64, arg } => {
                return Self::dense_number(ctx, arg, index, idx, guards);
            }
            ExprKind::Binary { op, lhs, rhs, .. } => {
                let symbol = match op {
                    BinOp::JsAdd | BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                    _ => return None,
                };
                let left = Self::dense_number(ctx, lhs, index, idx, guards)?;
                let right = Self::dense_number(ctx, rhs, index, idx, guards)?;
                return Some(format!("({left} {symbol} {right})"));
            }
            _ => return None,
        };
        guards.push(format!("{bits} < TACHYON_BOXED_MIN"));
        Some(format!("tachyon_raw_double({bits})"))
    }

    fn emit_stmt(
        &mut self,
        ctx: &mut FnEmitCtx<'a>,
        stmt: &Stmt,
        indent: usize,
    ) -> Result<(), CBackendError> {
        let pad = "    ".repeat(indent);
        match &stmt.kind {
            StmtKind::Expr(expr) => {
                let v = self.emit_expr(ctx, expr, indent)?;
                if expr.ty != ValType::None {
                    writeln!(self.out, "{pad}(void){v};")?;
                }
            }
            StmtKind::AssignLocal { local, value } => {
                let v = self.emit_expr(ctx, value, indent)?;
                let dst_ty = ctx.func.locals[local.0 as usize].ty;
                let coerced = if dst_ty == ValType::JsVal { self.emit_box_jsval(ctx, &v, value, indent)? } else { self.emit_coerce(ctx, &v, value.ty, dst_ty, indent)? };
                let lexpr = ctx.local_expr(*local);
                writeln!(self.out, "{pad}{lexpr} = {coerced};")?;
                if let ExprKind::NewObj { shape, .. } = &value.kind {
                    ctx.known_shapes.insert(*local, *shape);
                } else {
                    ctx.known_shapes.remove(local);
                }
            }
            StmtKind::AssignGlobal { name, value, safepoint } => {
                let v = self.emit_expr(ctx, value, indent)?;
                let boxed = self.emit_box_jsval(ctx, &v, value, indent)?;
                let mark = self.emit_root_enter(ctx, *safepoint, &[boxed.clone()], indent)?;
                writeln!(
                    self.out,
                    "{pad}_st = tachyon_set_global(cx, tachyon_str_{}, {boxed});",
                    name.0
                )?;
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
            }
            StmtKind::AssignUpvalue { slot, value } => {
                let v = self.emit_expr(ctx, value, indent)?;
                let boxed = self.emit_box_jsval(ctx, &v, value, indent)?;
                writeln!(self.out, "{pad}tachyon_upvalue_set_inline(cx, {slot}U, {boxed});")?;
            }
            StmtKind::PropSet { object, key, value, safepoint } => {
                let obj = self.emit_expr(ctx, object, indent)?;
                let obj_box = self.emit_coerce(ctx, &obj, object.ty, ValType::JsVal, indent)?;
                let mut extra_roots = vec![obj_box.clone()];
                match key {
                    PropKey::Named(sid) => {
                        let saved_t = ctx.active_temp_roots.len();
                        self.push_temp_root(ctx, &obj_box, indent)?;
                        let val = self.emit_expr(ctx, value, indent)?;
                        self.restore_temp_roots(ctx, saved_t, indent)?;
                        let val_box = self.emit_box_jsval(ctx, &val, value, indent)?;
                        extra_roots.push(val_box.clone());

                        // Compile-time constant shape guard fast path when object came from NewObj(keys)
                        if let ExprKind::Local(lid) = object.kind
                            && let Some(&shape_id) = ctx.known_shapes.get(&lid)
                            && let Some(slot_idx) = self.find_shape_slot(shape_id, *sid)
                        {
                            writeln!(
                                self.out,
                                "{pad}if (__builtin_expect(!tachyon_known_slot_set(cx, {obj_box}, tachyon_shape_cache_{0}, tachyon_shape_epoch_{0}, {slot_idx}U, {val_box}), 0)) {{",
                                shape_id.0
                            )?;
                            let ic_id = self.fresh_ic();
                            writeln!(self.out, "{pad}    static TachyonPropIC _ic_{ic_id} = TACHYON_PROP_IC_INIT;")?;
                            let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent + 1)?;
                            writeln!(
                                self.out,
                                "{pad}    _st = tachyon_prop_set_shared(cx, {obj_box}, tachyon_str_{}, {val_box}, &_ic_{ic_id});",
                                sid.0
                            )?;
                            self.emit_root_exit(ctx, mark, indent + 1)?;
                            self.emit_err_jump(ctx, indent + 1)?;
                            writeln!(self.out, "{pad}}}")?;
                            return Ok(());
                        }

                        let ic_id = self.fresh_ic();
                        writeln!(self.out, "{pad}static TachyonPropIC _ic_{ic_id} = TACHYON_PROP_IC_INIT;")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent)?;
                        let helper = if ctx.loop_depth > 0 {
                            "tachyon_prop_set_inline"
                        } else {
                            "tachyon_prop_set_shared"
                        };
                        writeln!(
                            self.out,
                            "{pad}_st = {helper}(cx, {obj_box}, tachyon_str_{}, {val_box}, &_ic_{ic_id});",
                            sid.0
                        )?;
                        self.emit_root_exit(ctx, mark, indent)?;
                        self.emit_err_jump(ctx, indent)?;
                    }
                    PropKey::Computed(kexpr) => {
                        let saved_t = ctx.active_temp_roots.len();
                        self.push_temp_root(ctx, &obj_box, indent)?;
                        let k = self.emit_expr(ctx, kexpr, indent)?;
                        let k_box = self.emit_coerce(ctx, &k, kexpr.ty, ValType::JsVal, indent)?;
                        extra_roots.push(k_box.clone());
                        self.push_temp_root(ctx, &k_box, indent)?;
                        let val = self.emit_expr(ctx, value, indent)?;
                        self.restore_temp_roots(ctx, saved_t, indent)?;
                        let val_box = self.emit_box_jsval(ctx, &val, value, indent)?;
                        extra_roots.push(val_box.clone());
                        writeln!(self.out, "{pad}if (__builtin_expect(!tachyon_computed_set_fast(cx, {obj_box}, {k_box}, {val_box}), 0)) {{")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent + 1)?;
                        writeln!(self.out, "{pad}    _st = tachyon_set_prop(cx, {obj_box}, {k_box}, {val_box});")?;
                        self.emit_root_exit(ctx, mark, indent + 1)?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        writeln!(self.out, "{pad}}}")?;
                    }
                }
            }
            StmtKind::ElemSet { container, index, value, safepoint, .. } => {
                // Fast hoisted buffer path inside hot fast-loop
                if let ExprKind::Local(lid) = container.kind
                    && let Some(fb) = ctx.fast_arrays.get(&lid).cloned()
                {
                    let idx_v = self.emit_expr(ctx, index, indent)?;
                    let (idx_i, idx_cond) = if index.ty == ValType::F64 {
                        let tmp_i = self.fresh_tmp("fidx");
                        writeln!(self.out, "{pad}int32_t {tmp_i} = tachyon_index_or_neg({idx_v});")?;
                        (tmp_i.clone(), format!("{tmp_i} >= 0 && (double){tmp_i} == ({idx_v}) && (uint32_t){tmp_i} < {}", fb.len_var))
                    } else {
                        let tmp_i = self.emit_coerce(ctx, &idx_v, index.ty, ValType::I32, indent)?;
                        (tmp_i.clone(), format!("(uint32_t){tmp_i} < {}", fb.len_var))
                    };
                    let mut guards = vec![idx_cond.clone()];
                    let mut done = None;
                    if fb.typed.is_none() && index.ty == ValType::F64
                        && let ExprKind::Local(id) = index.kind
                        && let ExprKind::Binary { op: BinOp::JsAdd, .. } = value.kind
                        && let Some(result) = Self::dense_number(ctx, value, id, &idx_i, &mut guards)
                    {
                        let label = self.fresh_lbl("dense_done");
                        writeln!(self.out, "{pad}if (__builtin_expect({}, 1)) {{", guards.join(" && "))?;
                        writeln!(self.out, "{pad}    {}[(uint32_t){idx_i}] = tachyon_box_f64({result});", fb.ptr_var)?;
                        writeln!(self.out, "{pad}    goto {label};")?;
                        writeln!(self.out, "{pad}}}")?;
                        done = Some(label);
                    }
                    let val_v = self.emit_expr(ctx, value, indent)?;
                    let pad_inner = "    ".repeat(indent + 1);
                    writeln!(self.out, "{pad}if (__builtin_expect({idx_cond}, 1)) {{")?;
                    match fb.typed {
                        None => {
                            let val_box = self.emit_box_jsval(ctx, &val_v, value, indent + 1)?;
                            writeln!(self.out, "{pad_inner}{}[(uint32_t){idx_i}] = {val_box};", fb.ptr_var)?;
                        }
                        Some(tk) => {
                            self.emit_typed_array_store(ctx, &fb.ptr_var, &idx_i, &val_v, value.ty, tk, indent + 1)?;
                        }
                    }
                    writeln!(self.out, "{pad}}} else {{")?;
                    let cont_box = ctx.local_expr(lid);
                    let idx_box = self.emit_coerce(ctx, &idx_v, index.ty, ValType::JsVal, indent + 1)?;
                    let val_box = self.emit_box_jsval(ctx, &val_v, value, indent + 1)?;
                    let mark = self.emit_root_enter(
                        ctx,
                        *safepoint,
                        &[cont_box.clone(), idx_box.clone(), val_box.clone()],
                        indent + 1,
                    )?;
                    writeln!(
                        self.out,
                        "{pad_inner}_st = tachyon_set_elem(cx, {cont_box}, {idx_box}, {val_box});"
                    )?;
                    self.emit_root_exit(ctx, mark, indent + 1)?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                    writeln!(self.out, "{pad}}}")?;
                    if let Some(label) = done { writeln!(self.out, "{label}: ;")?; }
                    return Ok(());
                }

                let cont = self.emit_expr(ctx, container, indent)?;
                let cont_box = self.emit_coerce(ctx, &cont, container.ty, ValType::JsVal, indent)?;
                let saved_t = ctx.active_temp_roots.len();
                self.push_temp_root(ctx, &cont_box, indent)?;
                let idx = self.emit_expr(ctx, index, indent)?;
                let idx_box = self.emit_coerce(ctx, &idx, index.ty, ValType::JsVal, indent)?;
                self.push_temp_root(ctx, &idx_box, indent)?;
                let val = self.emit_expr(ctx, value, indent)?;
                self.restore_temp_roots(ctx, saved_t, indent)?;
                let val_box = self.emit_box_jsval(ctx, &val, value, indent)?;
                let fast_ok = if index.ty == ValType::I32 || index.ty == ValType::U32 {
                    format!("((uint32_t)({idx}) < 0x80000000U && tachyon_elem_set_fast(cx, {cont_box}, (uint32_t)({idx}), {val_box}))")
                } else if index.ty == ValType::F64 {
                    let fi = self.fresh_tmp("fidx");
                    writeln!(self.out, "{pad}int32_t {fi} = tachyon_index_or_neg({idx});")?;
                    format!("((double){fi} == ({idx}) && {fi} >= 0 && tachyon_elem_set_fast(cx, {cont_box}, (uint32_t){fi}, {val_box}))")
                } else {
                    let fi = self.fresh_tmp("fidx");
                    writeln!(self.out, "{pad}int32_t {fi} = ((({idx_box}) >> 48) == 0xFFF9ULL) ? (int32_t)(uint32_t)({idx_box}) : -1;")?;
                    format!("({fi} >= 0 && tachyon_elem_set_fast(cx, {cont_box}, (uint32_t){fi}, {val_box}))")
                };
                writeln!(self.out, "{pad}if (__builtin_expect(!{fast_ok}, 0)) {{")?;
                let mark = self.emit_root_enter(
                    ctx,
                    *safepoint,
                    &[cont_box.clone(), idx_box.clone(), val_box.clone()],
                    indent + 1,
                )?;
                writeln!(
                    self.out,
                    "{pad}    _st = tachyon_set_elem(cx, {cont_box}, {idx_box}, {val_box});"
                )?;
                self.emit_root_exit(ctx, mark, indent + 1)?;
                self.emit_err_jump(ctx, indent + 1)?;
                writeln!(self.out, "{pad}}}")?;
            }
            StmtKind::Block { label, body } => {
                let end_lbl = self.fresh_lbl("blk_end");
                if label.is_some() {
                    ctx.break_targets.push((*label, end_lbl.clone()));
                }
                writeln!(self.out, "{pad}{{")?;
                for s in body {
                    self.emit_stmt(ctx, s, indent + 1)?;
                }
                writeln!(self.out, "{pad}}}")?;
                if label.is_some() {
                    ctx.break_targets.pop();
                    writeln!(self.out, "{end_lbl}: ;")?;
                }
            }
            StmtKind::If { cond, then_body, else_body } => {
                let cv = self.emit_expr(ctx, cond, indent)?;
                let cbool = self.emit_truthy(ctx, &cv, cond.ty, indent)?;
                writeln!(self.out, "{pad}if ({cbool}) {{")?;
                for s in then_body {
                    self.emit_stmt(ctx, s, indent + 1)?;
                }
                if let Some(eb) = else_body {
                    writeln!(self.out, "{pad}}} else {{")?;
                    for s in eb {
                        self.emit_stmt(ctx, s, indent + 1)?;
                    }
                }
                writeln!(self.out, "{pad}}}")?;
            }
            StmtKind::Loop { label, cond, update, body } => {
                // Hoist dense Array / TypedArray buffers once before the loop (single body,
                // no dual-body code explosion). Works for both outer and inner loops.
                let candidates: Vec<(LocalId, Option<TypedArrayKind>)> =
                    find_hoistable_containers(ctx.func, cond.as_ref(), body, update.as_deref())
                        .into_iter()
                        .filter(|(lid, _)| !ctx.fast_arrays.contains_key(lid))
                        .collect();

                if !candidates.is_empty() {
                    let mut bindings = Vec::new();
                    for (lid, typed) in &candidates {
                        let ptr_var = self.fresh_tmp("fbuf");
                        let len_var = self.fresh_tmp("flen");
                        let lexpr = ctx.local_expr(*lid);
                        match typed {
                            None => {
                                writeln!(self.out, "{pad}uint64_t *{ptr_var} = NULL;")?;
                                writeln!(self.out, "{pad}uint32_t {len_var} = 0;")?;
                                writeln!(
                                    self.out,
                                    "{pad}if (!tachyon_array_fast_buf(cx, {lexpr}, &{ptr_var}, &{len_var})) {{ {ptr_var} = NULL; {len_var} = 0U; }}"
                                )?;
                            }
                            Some(_) => {
                                writeln!(self.out, "{pad}uint8_t *{ptr_var} = NULL;")?;
                                writeln!(self.out, "{pad}uint32_t {len_var} = 0;")?;
                                writeln!(
                                    self.out,
                                    "{pad}if (!tachyon_ta_fast_buf(cx, {lexpr}, &{ptr_var}, &{len_var})) {{ {ptr_var} = NULL; {len_var} = 0U; }}"
                                )?;
                            }
                        }
                        bindings.push((*lid, FastBufBinding { ptr_var, len_var, typed: *typed }));
                    }
                    for (lid, fb) in &bindings {
                        ctx.fast_arrays.insert(*lid, fb.clone());
                    }
                    self.emit_loop_body(ctx, *label, cond.as_ref(), update.as_deref(), body, indent)?;
                    for (lid, _) in &bindings {
                        ctx.fast_arrays.remove(lid);
                    }
                } else {
                    self.emit_loop_body(ctx, *label, cond.as_ref(), update.as_deref(), body, indent)?;
                }
            }
            StmtKind::Switch { label, subject, cases, default_body } => {
                let end_lbl = self.fresh_lbl("sw_end");
                let subj = self.emit_expr(ctx, subject, indent)?;
                ctx.break_targets.push((*label, end_lbl.clone()));
                let mut case_lbls = Vec::with_capacity(cases.len());
                for _ in cases {
                    case_lbls.push(self.fresh_lbl("sw_case"));
                }
                let def_lbl = if default_body.is_some() {
                    Some(self.fresh_lbl("sw_def"))
                } else {
                    None
                };
                for (i, c) in cases.iter().enumerate() {
                    let tv = self.emit_expr(ctx, &c.test, indent)?;
                    let eq = self.emit_strict_eq(ctx, &subj, subject.ty, &tv, c.test.ty, indent)?;
                    writeln!(self.out, "{pad}if ({eq}) goto {};", case_lbls[i])?;
                }
                if let Some(dl) = &def_lbl {
                    writeln!(self.out, "{pad}goto {dl};")?;
                } else {
                    writeln!(self.out, "{pad}goto {end_lbl};")?;
                }
                for (i, c) in cases.iter().enumerate() {
                    writeln!(self.out, "{}: ;", case_lbls[i])?;
                    for s in &c.body {
                        self.emit_stmt(ctx, s, indent + 1)?;
                    }
                }
                if let (Some(dl), Some(db)) = (&def_lbl, default_body) {
                    writeln!(self.out, "{dl}: ;")?;
                    for s in db {
                        self.emit_stmt(ctx, s, indent + 1)?;
                    }
                }
                ctx.break_targets.pop();
                writeln!(self.out, "{end_lbl}: ;")?;
            }
            StmtKind::Break { label } => {
                if let Some(target) = find_target(&ctx.break_targets, *label) {
                    writeln!(self.out, "{pad}goto {target};")?;
                }
            }
            StmtKind::Continue { label } => {
                if let Some(target) = find_target(&ctx.continue_targets, *label) {
                    writeln!(self.out, "{pad}goto {target};")?;
                }
            }
            StmtKind::Return { value } => {
                if let Some(vexpr) = value {
                    let v = self.emit_expr(ctx, vexpr, indent)?;
                    if ctx.func.return_type != ValType::None {
                        let c = if ctx.func.return_type == ValType::JsVal { self.emit_box_jsval(ctx, &v, vexpr, indent)? } else { self.emit_coerce(ctx, &v, vexpr.ty, ctx.func.return_type, indent)? };
                        writeln!(self.out, "{pad}_ret_val = {c};")?;
                    }
                } else if ctx.func.return_type != ValType::None {
                    writeln!(self.out, "{pad}_ret_val = {};", c_zero(ctx.func.return_type))?;
                }
                writeln!(self.out, "{pad}goto L_fn_ret;")?;
            }
            StmtKind::Try { try_body, catch_local, catch_body, finally_body } => {
                let catch_lbl = self.fresh_lbl("catch");
                let fin_lbl = self.fresh_lbl("finally");
                let end_lbl = self.fresh_lbl("try_end");
                let saved_st = self.fresh_tmp("try_st");
                writeln!(self.out, "{pad}TachyonAbiStatus_t {saved_st} = TACHYON_ABI_STATUS_OK;")?;

                ctx.catch_targets.push(catch_lbl.clone());
                writeln!(self.out, "{pad}{{")?;
                for s in try_body {
                    self.emit_stmt(ctx, s, indent + 1)?;
                }
                writeln!(self.out, "{pad}}}")?;
                ctx.catch_targets.pop();
                writeln!(self.out, "{pad}goto {fin_lbl};")?;

                writeln!(self.out, "{catch_lbl}: ;")?;
                if let Some(cb) = catch_body {
                    let exc_var = self.fresh_tmp("exc");
                    writeln!(self.out, "{pad}uint64_t {exc_var} = tachyon_take_exception(cx);")?;
                    writeln!(self.out, "{pad}_st = TACHYON_ABI_STATUS_OK;")?;
                    if let Some(cl) = catch_local {
                        writeln!(self.out, "{pad}{} = {exc_var};", ctx.local_expr(*cl))?;
                    }
                    // If there is a finally block, an exception in catch must still run finally!
                    if finally_body.is_some() {
                        let catch_err_lbl = self.fresh_lbl("catch_err");
                        ctx.catch_targets.push(catch_err_lbl.clone());
                        for s in cb {
                            self.emit_stmt(ctx, s, indent + 1)?;
                        }
                        ctx.catch_targets.pop();
                        writeln!(self.out, "{pad}goto {fin_lbl};")?;
                        writeln!(self.out, "{catch_err_lbl}: ;")?;
                        writeln!(self.out, "{pad}{saved_st} = _st;")?;
                        writeln!(self.out, "{pad}_st = TACHYON_ABI_STATUS_OK;")?;
                    } else {
                        for s in cb {
                            self.emit_stmt(ctx, s, indent + 1)?;
                        }
                    }
                } else {
                    writeln!(self.out, "{pad}{saved_st} = _st;")?;
                    writeln!(self.out, "{pad}_st = TACHYON_ABI_STATUS_OK;")?;
                }

                writeln!(self.out, "{fin_lbl}: ;")?;
                if let Some(fb) = finally_body {
                    ctx.finally_depth += 1;
                    for s in fb {
                        self.emit_stmt(ctx, s, indent + 1)?;
                    }
                    ctx.finally_depth -= 1;
                }
                writeln!(self.out, "{pad}if ({saved_st} != TACHYON_ABI_STATUS_OK) {{")?;
                writeln!(self.out, "{pad}    _st = {saved_st};")?;
                self.emit_err_jump(ctx, indent + 1)?;
                writeln!(self.out, "{pad}}}")?;
                writeln!(self.out, "{end_lbl}: ;")?;
            }
            StmtKind::Throw { value, .. } => {
                let v = self.emit_expr(ctx, value, indent)?;
                let boxed = self.emit_box_jsval(ctx, &v, value, indent)?;
                writeln!(self.out, "{pad}_st = tachyon_throw(cx, {boxed});")?;
                self.emit_err_jump(ctx, indent)?;
            }
        }
        Ok(())
    }

    fn emit_loop_body(
        &mut self,
        ctx: &mut FnEmitCtx<'a>,
        label: Option<LabelId>,
        cond: Option<&Expr>,
        update: Option<&[Stmt]>,
        body: &[Stmt],
        indent: usize,
    ) -> Result<(), CBackendError> {
        let pad = "    ".repeat(indent);
        let head_lbl = self.fresh_lbl("loop_head");
        let cont_lbl = self.fresh_lbl("loop_cont");
        let end_lbl = self.fresh_lbl("loop_end");

        ctx.loop_depth += 1;
        ctx.break_targets.push((label, end_lbl.clone()));
        ctx.continue_targets.push((label, cont_lbl.clone()));

        writeln!(self.out, "{head_lbl}: ;")?;
        if let Some(c) = cond {
            let cv = self.emit_expr(ctx, c, indent)?;
            let cb = self.emit_truthy(ctx, &cv, c.ty, indent)?;
            writeln!(self.out, "{pad}if (!({cb})) goto {end_lbl};")?;
        }
        for s in body {
            self.emit_stmt(ctx, s, indent)?;
        }
        writeln!(self.out, "{cont_lbl}: ;")?;
        if let Some(up) = update {
            for s in up {
                self.emit_stmt(ctx, s, indent)?;
            }
        }
        writeln!(self.out, "{pad}goto {head_lbl};")?;
        writeln!(self.out, "{end_lbl}: ;")?;

        ctx.continue_targets.pop();
        ctx.break_targets.pop();
        ctx.loop_depth -= 1;
        Ok(())
    }

    fn emit_expr(
        &mut self,
        ctx: &mut FnEmitCtx<'a>,
        expr: &Expr,
        indent: usize,
    ) -> Result<String, CBackendError> {
        let pad = "    ".repeat(indent);
        match &expr.kind {
            ExprKind::Const(lit) => match lit {
                ConstLit::I32(v) => {
                    if *v == i32::MIN {
                        Ok("(-2147483647 - 1)".to_owned())
                    } else {
                        Ok(format!("({v})"))
                    }
                }
                ConstLit::U32(v) => Ok(format!("({v}U)")),
                ConstLit::F64(v) => Ok(fmt_c_f64(*v)),
                ConstLit::Bool(b) => Ok(if *b { "1".to_owned() } else { "0".to_owned() }),
                ConstLit::Null => Ok("TACHYON_VAL_NULL".to_owned()),
                ConstLit::Undefined => Ok("TACHYON_VAL_UNDEFINED".to_owned()),
                ConstLit::String(sid) => {
                    writeln!(
                        self.out,
                        "{pad}if (__builtin_expect(tachyon_sval_hv_{0} != (const void *)tachyon_heap_view(cx), 0)) {{",
                        sid.0
                    )?;
                    writeln!(
                        self.out,
                        "{pad}    _st = tachyon_const_string(cx, tachyon_str_{0}, &tachyon_sval_{0});",
                        sid.0
                    )?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    writeln!(
                        self.out,
                        "{pad}    tachyon_sval_hv_{0} = (const void *)tachyon_heap_view(cx);",
                        sid.0
                    )?;
                    writeln!(self.out, "{pad}}}")?;
                    let dst = format!("tachyon_sval_{}", sid.0);
                    ctx.non_heap_temps.insert(dst.clone());
                    Ok(dst)
                }
            },
            ExprKind::Local(lid) => Ok(ctx.local_expr(*lid)),
            ExprKind::This => {
                if let Some(s) = ctx.this_root_slot {
                    Ok(format!("_rslots[{s}]"))
                } else {
                    Ok("_this".to_owned())
                }
            },
            ExprKind::GlobalGet { name } => {
                let dst = self.fresh_tmp("glob");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, None, &[], indent)?;
                writeln!(
                    self.out,
                    "{pad}_st = tachyon_get_global(cx, tachyon_str_{}, &{dst});",
                    name.0
                )?;
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                Ok(dst)
            }
            ExprKind::UpvalueGet { slot } => {
                let raw = self.fresh_tmp("upv");
                writeln!(self.out, "{pad}uint64_t {raw} = tachyon_upvalue_get_inline(cx, {slot}U);")?;
                self.emit_coerce(ctx, &raw, ValType::JsVal, expr.ty, indent)
            }
            ExprKind::Binary { op, lhs, rhs, safepoint } => {
                let l = self.emit_expr(ctx, lhs, indent)?;
                let saved_t = ctx.active_temp_roots.len();
                if lhs.ty == ValType::JsVal {
                    self.push_temp_root(ctx, &l, indent)?;
                }
                let r = self.emit_expr(ctx, rhs, indent)?;
                self.restore_temp_roots(ctx, saved_t, indent)?;
                let dst = self.fresh_tmp("bin");
                match op {
                    BinOp::JsAdd => {
                        let lb = self.emit_box_jsval(ctx, &l, lhs, indent)?;
                        let rb = self.emit_box_jsval(ctx, &r, rhs, indent)?;
                        writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                        writeln!(self.out, "{pad}if (!tachyon_add_num_fast({lb}, {rb}, &{dst})) {{")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[lb.clone(), rb.clone()], indent + 1)?;
                        writeln!(self.out, "{pad}    _st = tachyon_add(cx, {lb}, {rb}, &{dst});")?;
                        self.emit_root_exit(ctx, mark, indent + 1)?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                        writeln!(self.out, "{pad}}}")?;
                        Ok(dst)
                    }
                    BinOp::JsEq => {
                        let lb = self.emit_box_jsval(ctx, &l, lhs, indent)?;
                        let rb = self.emit_box_jsval(ctx, &r, rhs, indent)?;
                        let b = self.fresh_tmp("eq");
                        writeln!(self.out, "{pad}bool {b} = false;")?;
                        writeln!(self.out, "{pad}if (__builtin_expect(!tachyon_eq_num_fast({lb}, {rb}, &{b}), 0)) {{")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[lb.clone(), rb.clone()], indent + 1)?;
                        writeln!(self.out, "{pad}    _st = tachyon_eq(cx, {lb}, {rb}, &{b});")?;
                        self.emit_root_exit(ctx, mark, indent + 1)?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                        writeln!(self.out, "{pad}}}")?;
                        writeln!(self.out, "{pad}int32_t {dst} = {b} ? 1 : 0;")?;
                        Ok(dst)
                    }
                    BinOp::JsStrictEq => self.emit_strict_eq(ctx, &l, lhs.ty, &r, rhs.ty, indent),
                    BinOp::JsLt | BinOp::JsLe | BinOp::JsGt | BinOp::JsGe => {
                        let lb = self.emit_box_jsval(ctx, &l, lhs, indent)?;
                        let rb = self.emit_box_jsval(ctx, &r, rhs, indent)?;
                        let cmp_op = match op {
                            BinOp::JsLt => "TACHYON_ABI_CMP_OP_LT",
                            BinOp::JsLe => "TACHYON_ABI_CMP_OP_LTE",
                            BinOp::JsGt => "TACHYON_ABI_CMP_OP_GT",
                            BinOp::JsGe => "TACHYON_ABI_CMP_OP_GTE",
                            _ => unreachable!(),
                        };
                        let b = self.fresh_tmp("cmp");
                        writeln!(self.out, "{pad}bool {b} = false;")?;
                        writeln!(self.out, "{pad}if (__builtin_expect(!tachyon_cmp_num_fast({cmp_op}, {lb}, {rb}, &{b}), 0)) {{")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[lb.clone(), rb.clone()], indent + 1)?;
                        writeln!(self.out, "{pad}    _st = tachyon_cmp(cx, {cmp_op}, {lb}, {rb}, &{b});")?;
                        self.emit_root_exit(ctx, mark, indent + 1)?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                        writeln!(self.out, "{pad}}}")?;
                        writeln!(self.out, "{pad}int32_t {dst} = {b} ? 1 : 0;")?;
                        Ok(dst)
                    }
                    BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr | BinOp::UShr => {
                        let li = self.emit_coerce(ctx, &l, lhs.ty, ValType::I32, indent)?;
                        let ri = self.emit_coerce(ctx, &r, rhs.ty, ValType::I32, indent)?;
                        match op {
                            BinOp::BitAnd => writeln!(self.out, "{pad}int32_t {dst} = ({li}) & ({ri});")?,
                            BinOp::BitOr => writeln!(self.out, "{pad}int32_t {dst} = ({li}) | ({ri});")?,
                            BinOp::BitXor => writeln!(self.out, "{pad}int32_t {dst} = ({li}) ^ ({ri});")?,
                            BinOp::Shl => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((uint32_t)({li}) << ((uint32_t)({ri}) & 31U));")?,
                            BinOp::Shr => writeln!(self.out, "{pad}int32_t {dst} = ({li}) >> ((uint32_t)({ri}) & 31U);")?,
                            BinOp::UShr => writeln!(self.out, "{pad}uint32_t {dst} = ((uint32_t)({li})) >> ((uint32_t)({ri}) & 31U);")?,
                            _ => unreachable!(),
                        }
                        Ok(dst)
                    }
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        let op_s = match op {
                            BinOp::Eq => "==",
                            BinOp::Ne => "!=",
                            BinOp::Lt => "<",
                            BinOp::Le => "<=",
                            BinOp::Gt => ">",
                            BinOp::Ge => ">=",
                            _ => unreachable!(),
                        };
                        if lhs.ty == ValType::I32 && rhs.ty == ValType::I32 {
                            writeln!(self.out, "{pad}int32_t {dst} = (({l}) {op_s} ({r})) ? 1 : 0;")?;
                        } else {
                            let lf = self.emit_coerce(ctx, &l, lhs.ty, ValType::F64, indent)?;
                            let rf = self.emit_coerce(ctx, &r, rhs.ty, ValType::F64, indent)?;
                            writeln!(self.out, "{pad}int32_t {dst} = (({lf}) {op_s} ({rf})) ? 1 : 0;")?;
                        }
                        Ok(dst)
                    }
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                        if expr.ty == ValType::I32 {
                            let li = self.emit_coerce(ctx, &l, lhs.ty, ValType::I32, indent)?;
                            let ri = self.emit_coerce(ctx, &r, rhs.ty, ValType::I32, indent)?;
                            match op {
                                BinOp::Add => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((uint32_t)({li}) + (uint32_t)({ri}));")?,
                                BinOp::Sub => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((uint32_t)({li}) - (uint32_t)({ri}));")?,
                                BinOp::Mul => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((uint32_t)({li}) * (uint32_t)({ri}));")?,
                                BinOp::Div => writeln!(self.out, "{pad}int32_t {dst} = tachyon_to_i32((double)({li}) / (double)({ri}));")?,
                                BinOp::Rem => writeln!(self.out, "{pad}int32_t {dst} = tachyon_to_i32(fmod((double)({li}), (double)({ri})));")?,
                                _ => unreachable!(),
                            }
                        } else {
                            let lf = self.emit_coerce(ctx, &l, lhs.ty, ValType::F64, indent)?;
                            let rf = self.emit_coerce(ctx, &r, rhs.ty, ValType::F64, indent)?;
                            match op {
                                BinOp::Add => writeln!(self.out, "{pad}double {dst} = ({lf}) + ({rf});")?,
                                BinOp::Sub => writeln!(self.out, "{pad}double {dst} = ({lf}) - ({rf});")?,
                                BinOp::Mul => writeln!(self.out, "{pad}double {dst} = ({lf}) * ({rf});")?,
                                BinOp::Div => writeln!(self.out, "{pad}double {dst} = ({lf}) / ({rf});")?,
                                BinOp::Rem => writeln!(self.out, "{pad}double {dst} = tachyon_fmod_fast({lf}, {rf});")?,
                                _ => unreachable!(),
                            }
                        }
                        Ok(dst)
                    }
                }
            }
            ExprKind::Unary { op, arg, safepoint } => {
                let a = self.emit_expr(ctx, arg, indent)?;
                let dst = self.fresh_tmp("un");
                match op {
                    UnOp::Neg => {
                        if expr.ty == ValType::I32 {
                            let ai = self.emit_coerce(ctx, &a, arg.ty, ValType::I32, indent)?;
                            writeln!(self.out, "{pad}int32_t {dst} = (int32_t)(0U - (uint32_t)({ai}));")?;
                        } else {
                            let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                            writeln!(self.out, "{pad}double {dst} = -({af});")?;
                        }
                        Ok(dst)
                    }
                    UnOp::Not => {
                        let b = self.emit_truthy(ctx, &a, arg.ty, indent)?;
                        writeln!(self.out, "{pad}int32_t {dst} = ({b}) ? 0 : 1;")?;
                        Ok(dst)
                    }
                    UnOp::BitNot => {
                        let ai = self.emit_coerce(ctx, &a, arg.ty, ValType::I32, indent)?;
                        writeln!(self.out, "{pad}int32_t {dst} = ~({ai});")?;
                        Ok(dst)
                    }
                    UnOp::Abs => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = fabs({af});")?;
                        Ok(dst)
                    }
                    UnOp::Floor => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = floor({af});")?;
                        Ok(dst)
                    }
                    UnOp::Ceil => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = ceil({af});")?;
                        Ok(dst)
                    }
                    UnOp::Trunc => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = trunc({af});")?;
                        Ok(dst)
                    }
                    UnOp::Round => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = tachyon_js_round({af});")?;
                        Ok(dst)
                    }
                    UnOp::Sqrt => {
                        let af = self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)?;
                        writeln!(self.out, "{pad}double {dst} = sqrt({af});")?;
                        Ok(dst)
                    }
                    UnOp::JsTruthy => self.emit_truthy(ctx, &a, arg.ty, indent),
                    UnOp::JsTypeof => {
                        let ab = self.emit_coerce(ctx, &a, arg.ty, ValType::JsVal, indent)?;
                        writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[ab.clone()], indent)?;
                        writeln!(self.out, "{pad}_st = tachyon_typeof(cx, {ab}, &{dst});")?;
                        self.emit_root_exit(ctx, mark, indent)?;
                        self.emit_err_jump(ctx, indent)?;
                        Ok(dst)
                    }
                    UnOp::JsToNumber => {
                        if arg.ty.is_numeric() {
                            self.emit_coerce(ctx, &a, arg.ty, ValType::F64, indent)
                        } else {
                            let ab = self.emit_coerce(ctx, &a, arg.ty, ValType::JsVal, indent)?;
                            writeln!(self.out, "{pad}double {dst} = 0.0;")?;
                            writeln!(self.out, "{pad}if (!tachyon_try_unbox_f64({ab}, &{dst})) {{")?;
                            let mark = self.emit_root_enter(ctx, *safepoint, &[ab.clone()], indent + 1)?;
                            writeln!(self.out, "{pad}    _st = tachyon_to_number(cx, {ab}, &{dst});")?;
                            self.emit_root_exit(ctx, mark, indent + 1)?;
                            self.emit_err_jump(ctx, indent + 1)?;
                            self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                            writeln!(self.out, "{pad}}}")?;
                            Ok(dst)
                        }
                    }
                }
            }
            ExprKind::Convert { op, arg } => {
                let a = self.emit_expr(ctx, arg, indent)?;
                let dst = self.fresh_tmp("cvt");
                match op {
                    ConvertOp::I32ToF64 => writeln!(self.out, "{pad}double {dst} = (double)({a});")?,
                    ConvertOp::U32ToF64 => writeln!(self.out, "{pad}double {dst} = (double)({a});")?,
                    ConvertOp::F64ToI32 => writeln!(self.out, "{pad}int32_t {dst} = tachyon_to_i32({a});")?,
                    ConvertOp::F64ToU32 => writeln!(self.out, "{pad}uint32_t {dst} = tachyon_to_u32({a});")?,
                    ConvertOp::I32ToU32 => writeln!(self.out, "{pad}uint32_t {dst} = (uint32_t)({a});")?,
                    ConvertOp::U32ToI32 => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)({a});")?,
                    ConvertOp::BoxI32 => writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_i32({a});")?,
                    ConvertOp::BoxU32 => writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_u32({a});")?,
                    ConvertOp::BoxF64 => writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_f64({a});")?,
                    ConvertOp::BoxBool => writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_bool({a});")?,
                    ConvertOp::UnboxI32 => {
                        writeln!(self.out, "{pad}int32_t {dst} = tachyon_unbox_i32_fast(cx, {a}, &_st);")?;
                        self.emit_err_jump(ctx, indent)?;
                    }
                    ConvertOp::UnboxF64 => {
                        writeln!(self.out, "{pad}double {dst} = tachyon_unbox_f64_fast(cx, {a}, &_st);")?;
                        self.emit_err_jump(ctx, indent)?;
                    }
                    ConvertOp::UnboxBool => {
                        writeln!(self.out, "{pad}int32_t {dst} = tachyon_truthy_fast(cx, {a});")?;
                    }
                }
                Ok(dst)
            }
            ExprKind::Select { cond, then_expr, else_expr } => {
                let cv = self.emit_expr(ctx, cond, indent)?;
                let cb = self.emit_truthy(ctx, &cv, cond.ty, indent)?;
                let dst = self.fresh_tmp("sel");
                if expr.ty != ValType::None {
                    writeln!(self.out, "{pad}{} {dst} = {};", c_type(expr.ty), c_zero(expr.ty))?;
                }
                writeln!(self.out, "{pad}if ({cb}) {{")?;
                let tv = self.emit_expr(ctx, then_expr, indent + 1)?;
                if expr.ty != ValType::None {
                    let tc = self.emit_coerce(ctx, &tv, then_expr.ty, expr.ty, indent + 1)?;
                    writeln!(self.out, "{pad}    {dst} = {tc};")?;
                }
                writeln!(self.out, "{pad}}} else {{")?;
                let ev = self.emit_expr(ctx, else_expr, indent + 1)?;
                if expr.ty != ValType::None {
                    let ec = self.emit_coerce(ctx, &ev, else_expr.ty, expr.ty, indent + 1)?;
                    writeln!(self.out, "{pad}    {dst} = {ec};")?;
                }
                writeln!(self.out, "{pad}}}")?;
                Ok(dst)
            }
            ExprKind::NewObj { shape, values, safepoint } => {
                let mut vals = Vec::with_capacity(values.len());
                let saved_temps = ctx.active_temp_roots.len();
                for vexpr in values {
                    let v = self.emit_expr(ctx, vexpr, indent)?;
                    let vb = self.emit_box_jsval(ctx, &v, vexpr, indent)?;
                    self.push_temp_root(ctx, &vb, indent)?;
                    vals.push(vb);
                }
                self.restore_temp_roots(ctx, saved_temps, indent)?;
                let dst = self.fresh_tmp("obj");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, *safepoint, &vals, indent)?;
                if vals.is_empty() {
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_new_object_lit_cached(cx, NULL, NULL, 0U, &tachyon_shape_cache_{0}, &tachyon_shape_epoch_{0}, &{dst});",
                        shape.0
                    )?;
                } else {
                    let arr_var = self.fresh_tmp("ovals");
                    writeln!(
                        self.out,
                        "{pad}uint64_t {arr_var}[{}] = {{ {} }};",
                        vals.len(),
                        vals.join(", ")
                    )?;
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_new_object_lit_cached(cx, tachyon_shape_keys_{0}, {arr_var}, {1}U, &tachyon_shape_cache_{0}, &tachyon_shape_epoch_{0}, &{dst});",
                        shape.0,
                        vals.len()
                    )?;
                }
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                Ok(dst)
            }
            ExprKind::NewArray { elements, safepoint } => {
                let mut vals = Vec::with_capacity(elements.len());
                let saved_temps = ctx.active_temp_roots.len();
                for eexpr in elements {
                    let v = self.emit_expr(ctx, eexpr, indent)?;
                    let vb = self.emit_box_jsval(ctx, &v, eexpr, indent)?;
                    self.push_temp_root(ctx, &vb, indent)?;
                    vals.push(vb);
                }
                self.restore_temp_roots(ctx, saved_temps, indent)?;
                let dst = self.fresh_tmp("arr");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, *safepoint, &vals, indent)?;
                if vals.is_empty() {
                    writeln!(self.out, "{pad}_st = tachyon_new_array(cx, NULL, 0U, &{dst});")?;
                } else {
                    let arr_var = self.fresh_tmp("aelems");
                    writeln!(
                        self.out,
                        "{pad}uint64_t {arr_var}[{}] = {{ {} }};",
                        vals.len(),
                        vals.join(", ")
                    )?;
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_new_array(cx, {arr_var}, {}U, &{dst});",
                        vals.len()
                    )?;
                }
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                Ok(dst)
            }
            ExprKind::NewTypedArray { kind, arg, safepoint } => {
                let a = self.emit_expr(ctx, arg, indent)?;
                let ab = self.emit_coerce(ctx, &a, arg.ty, ValType::JsVal, indent)?;
                let ctor_name = typed_array_ctor_name(*kind);
                let ctor_var = self.fresh_tmp("tactor");
                let dst = self.fresh_tmp("ta");
                writeln!(self.out, "{pad}uint64_t {ctor_var} = TACHYON_VAL_UNDEFINED;")?;
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, *safepoint, &[ab.clone()], indent)?;
                writeln!(
                    self.out,
                    "{pad}_st = tachyon_get_global(cx, TACHYON_ABI_STR(\"{ctor_name}\"), &{ctor_var});"
                )?;
                self.emit_err_jump(ctx, indent)?;
                writeln!(self.out, "{pad}uint64_t {dst}_args[1] = {{ {ab} }};")?;
                writeln!(
                    self.out,
                    "{pad}_st = tachyon_construct(cx, {ctor_var}, {dst}_args, 1U, &{dst});"
                )?;
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                Ok(dst)
            }
            ExprKind::PropGet { object, key, safepoint } => {
                let obj = self.emit_expr(ctx, object, indent)?;
                let obj_box = self.emit_coerce(ctx, &obj, object.ty, ValType::JsVal, indent)?;
                let dst = self.fresh_tmp("prop");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                match key {
                    PropKey::Named(sid) => {
                        // Compile-time constant shape guard fast path
                        if let ExprKind::Local(lid) = object.kind
                            // Array loads lose their static shape. Speculate when only
                            // one literal layout exists, still checking shape and epoch.
                            && let Some(shape_id) = ctx.known_shapes.get(&lid).copied().or_else(|| {
                                (self.module.shapes.len() == 1).then_some(ShapeDescId(0))
                            })
                            && let Some(slot_idx) = self.find_shape_slot(shape_id, *sid)
                        {
                            writeln!(
                                self.out,
                                "{pad}if (__builtin_expect(!tachyon_known_slot_get(cx, {obj_box}, tachyon_shape_cache_{0}, tachyon_shape_epoch_{0}, {slot_idx}U, &{dst}), 0)) {{",
                                shape_id.0
                            )?;
                            let ic_id = self.fresh_ic();
                            writeln!(self.out, "{pad}    static TachyonPropIC _ic_{ic_id} = TACHYON_PROP_IC_INIT;")?;
                            let mark = self.emit_root_enter(ctx, *safepoint, &[obj_box.clone()], indent + 1)?;
                            writeln!(
                                self.out,
                                "{pad}    _st = tachyon_prop_get_shared(cx, {obj_box}, tachyon_str_{}, &_ic_{ic_id}, &{dst});",
                                sid.0
                            )?;
                            self.emit_root_exit(ctx, mark, indent + 1)?;
                            self.emit_err_jump(ctx, indent + 1)?;
                            writeln!(self.out, "{pad}}}")?;
                            return self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent);
                        }

                        let ic_id = self.fresh_ic();
                        writeln!(self.out, "{pad}static TachyonPropIC _ic_{ic_id} = TACHYON_PROP_IC_INIT;")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[obj_box.clone()], indent)?;
                        let helper = if ctx.loop_depth > 0 {
                            "tachyon_prop_get_inline"
                        } else {
                            "tachyon_prop_get_shared"
                        };
                        writeln!(
                            self.out,
                            "{pad}_st = {helper}(cx, {obj_box}, tachyon_str_{}, &_ic_{ic_id}, &{dst});",
                            sid.0
                        )?;
                        self.emit_root_exit(ctx, mark, indent)?;
                        self.emit_err_jump(ctx, indent)?;
                    }
                    PropKey::Computed(kexpr) => {
                        let saved_t = ctx.active_temp_roots.len();
                        self.push_temp_root(ctx, &obj_box, indent)?;
                        let k = self.emit_expr(ctx, kexpr, indent)?;
                        self.restore_temp_roots(ctx, saved_t, indent)?;
                        let k_box = self.emit_coerce(ctx, &k, kexpr.ty, ValType::JsVal, indent)?;
                        writeln!(self.out, "{pad}if (__builtin_expect(!tachyon_computed_get_fast(cx, {obj_box}, {k_box}, &{dst}), 0)) {{")?;
                        let mark = self.emit_root_enter(ctx, *safepoint, &[obj_box.clone(), k_box.clone()], indent + 1)?;
                        writeln!(self.out, "{pad}    _st = tachyon_get_prop(cx, {obj_box}, {k_box}, &{dst});")?;
                        self.emit_root_exit(ctx, mark, indent + 1)?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        writeln!(self.out, "{pad}}}")?;
                    }
                }
                self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent)
            }
            ExprKind::ElemGet { container, index, safepoint, .. } => {
                // Fast hoisted buffer path inside hot fast-loop
                if let ExprKind::Local(lid) = container.kind
                    && let Some(fb) = ctx.fast_arrays.get(&lid).cloned()
                {
                    let idx_v = self.emit_expr(ctx, index, indent)?;
                    let (idx_i, idx_cond) = if index.ty == ValType::F64 {
                        let tmp_i = self.fresh_tmp("fidx");
                        writeln!(self.out, "{pad}int32_t {tmp_i} = tachyon_index_or_neg({idx_v});")?;
                        (tmp_i.clone(), format!("{tmp_i} >= 0 && (double){tmp_i} == ({idx_v}) && (uint32_t){tmp_i} < {}", fb.len_var))
                    } else {
                        let tmp_i = self.emit_coerce(ctx, &idx_v, index.ty, ValType::I32, indent)?;
                        (tmp_i.clone(), format!("(uint32_t){tmp_i} < {}", fb.len_var))
                    };
                    let dst = self.fresh_tmp("felem");
                    writeln!(self.out, "{pad}{} {dst} = {};", c_type(expr.ty), c_zero(expr.ty))?;
                    let pad_inner = "    ".repeat(indent + 1);
                    writeln!(self.out, "{pad}if (__builtin_expect({idx_cond}, 1)) {{")?;
                    match fb.typed {
                        None => {
                            let raw = self.fresh_tmp("fraw");
                            writeln!(self.out, "{pad_inner}uint64_t {raw} = {}[(uint32_t){idx_i}];", fb.ptr_var)?;
                            let c = self.emit_coerce(ctx, &raw, ValType::JsVal, expr.ty, indent + 1)?;
                            writeln!(self.out, "{pad_inner}{dst} = {c};")?;
                        }
                        Some(tk) => {
                            let loaded = self.emit_typed_array_load(&fb.ptr_var, &idx_i, tk, indent + 1)?;
                            let loaded_ty = typed_array_val_type(tk);
                            let c = self.emit_coerce(ctx, &loaded, loaded_ty, expr.ty, indent + 1)?;
                            writeln!(self.out, "{pad_inner}{dst} = {c};")?;
                        }
                    }
                    writeln!(self.out, "{pad}}} else {{")?;
                    let cont_box = ctx.local_expr(lid);
                    let idx_box = self.emit_coerce(ctx, &idx_v, index.ty, ValType::JsVal, indent + 1)?;
                    let raw_fb = self.fresh_tmp("elemfb");
                    writeln!(self.out, "{pad_inner}uint64_t {raw_fb} = TACHYON_VAL_UNDEFINED;")?;
                    let mark = self.emit_root_enter(ctx, *safepoint, &[cont_box.clone(), idx_box.clone()], indent + 1)?;
                    writeln!(self.out, "{pad_inner}_st = tachyon_get_elem(cx, {cont_box}, {idx_box}, &{raw_fb});")?;
                    self.emit_root_exit(ctx, mark, indent + 1)?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                    let c = self.emit_coerce(ctx, &raw_fb, ValType::JsVal, expr.ty, indent + 1)?;
                    writeln!(self.out, "{pad_inner}{dst} = {c};")?;
                    writeln!(self.out, "{pad}}}")?;
                    return Ok(dst);
                }

                let cont = self.emit_expr(ctx, container, indent)?;
                let cont_box = self.emit_coerce(ctx, &cont, container.ty, ValType::JsVal, indent)?;
                let saved_t = ctx.active_temp_roots.len();
                self.push_temp_root(ctx, &cont_box, indent)?;
                let idx = self.emit_expr(ctx, index, indent)?;
                self.restore_temp_roots(ctx, saved_t, indent)?;
                let dst = self.fresh_tmp("elem");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let fast_ok = if index.ty == ValType::I32 || index.ty == ValType::U32 {
                    format!("((uint32_t)({idx}) < 0x80000000U && tachyon_elem_get_fast(cx, {cont_box}, (uint32_t)({idx}), &{dst}))")
                } else if index.ty == ValType::F64 {
                    let fi = self.fresh_tmp("fidx");
                    writeln!(self.out, "{pad}int32_t {fi} = tachyon_index_or_neg({idx});")?;
                    format!("((double){fi} == ({idx}) && {fi} >= 0 && tachyon_elem_get_fast(cx, {cont_box}, (uint32_t){fi}, &{dst}))")
                } else {
                    let fi = self.fresh_tmp("fidx");
                    writeln!(self.out, "{pad}int32_t {fi} = ((({idx}) >> 48) == 0xFFF9ULL) ? (int32_t)(uint32_t)({idx}) : -1;")?;
                    format!("({fi} >= 0 && tachyon_elem_get_fast(cx, {cont_box}, (uint32_t){fi}, &{dst}))")
                };
                writeln!(self.out, "{pad}if (__builtin_expect(!{fast_ok}, 0)) {{")?;
                let idx_box = self.emit_coerce(ctx, &idx, index.ty, ValType::JsVal, indent + 1)?;
                let mark = self.emit_root_enter(ctx, *safepoint, &[cont_box.clone(), idx_box.clone()], indent + 1)?;
                writeln!(self.out, "{pad}    _st = tachyon_get_elem(cx, {cont_box}, {idx_box}, &{dst});")?;
                self.emit_root_exit(ctx, mark, indent + 1)?;
                self.emit_err_jump(ctx, indent + 1)?;
                writeln!(self.out, "{pad}}}")?;
                self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent)
            }
            ExprKind::LenGet { container } => {
                if let ExprKind::Local(lid) = container.kind
                    && let Some(fb) = ctx.fast_arrays.get(&lid).cloned()
                {
                    let dst = self.fresh_tmp("len");
                    let lexpr = ctx.local_expr(lid);
                    writeln!(self.out, "{pad}uint32_t {dst} = 0U;")?;
                    writeln!(self.out, "{pad}if (__builtin_expect({} != NULL, 1)) {{", fb.ptr_var)?;
                    writeln!(self.out, "{pad}    {dst} = {};", fb.len_var)?;
                    writeln!(self.out, "{pad}}} else {{")?;
                    writeln!(self.out, "{pad}    _st = tachyon_len_get(cx, {lexpr}, &{dst});")?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    writeln!(self.out, "{pad}}}")?;
                    return Ok(dst);
                }
                let cont = self.emit_expr(ctx, container, indent)?;
                let cont_box = self.emit_coerce(ctx, &cont, container.ty, ValType::JsVal, indent)?;
                let dst = self.fresh_tmp("len");
                writeln!(self.out, "{pad}uint32_t {dst} = 0U;")?;
                writeln!(self.out, "{pad}if (__builtin_expect((({cont_box}) >> 48) == 0xFFFBULL && (uint32_t)({cont_box}) < tachyon_heap_view(cx)->objects_len && tachyon_heap_view(cx)->objects_ptr[(uint32_t)({cont_box})].kind == 1U, 1)) {{")?;
                writeln!(self.out, "{pad}    {dst} = tachyon_heap_view(cx)->objects_ptr[(uint32_t)({cont_box})].payload;")?;
                writeln!(self.out, "{pad}}} else {{")?;
                let mark = self.emit_root_enter(ctx, None, &[cont_box.clone()], indent + 1)?;
                writeln!(self.out, "{pad}    _st = tachyon_len_get(cx, {cont_box}, &{dst});")?;
                self.emit_root_exit(ctx, mark, indent + 1)?;
                self.emit_err_jump(ctx, indent + 1)?;
                writeln!(self.out, "{pad}}}")?;
                Ok(dst)
            }
            ExprKind::CallDirect { func, args, safepoint } => {
                let target = &self.module.functions[func.0 as usize];
                let mut evaluated = Vec::with_capacity(args.len());
                let mut extra_roots = Vec::new();
                let saved_temps = ctx.active_temp_roots.len();
                for (i, aexpr) in args.iter().enumerate() {
                    let v = self.emit_expr(ctx, aexpr, indent)?;
                    let target_ty = target
                        .params
                        .get(i)
                        .map(|pid| target.locals[pid.0 as usize].ty)
                        .unwrap_or(ValType::JsVal);
                    let c = if target_ty == ValType::JsVal {
                        self.emit_box_jsval(ctx, &v, aexpr, indent)?
                    } else {
                        self.emit_coerce(ctx, &v, aexpr.ty, target_ty, indent)?
                    };
                    if target_ty == ValType::JsVal {
                        self.push_temp_root(ctx, &c, indent)?;
                        extra_roots.push(c.clone());
                    }
                    evaluated.push((c, target_ty));
                }
                self.restore_temp_roots(ctx, saved_temps, indent)?;
                // Pad missing parameters with default zero/undefined values
                for i in evaluated.len()..target.params.len() {
                    let pid = target.params[i];
                    let ty = target.locals[pid.0 as usize].ty;
                    evaluated.push((c_zero(ty).to_owned(), ty));
                }
                let dst = self.fresh_tmp("call");
                if target.return_type != ValType::None {
                    writeln!(
                        self.out,
                        "{pad}{} {dst} = {};",
                        c_type(target.return_type),
                        c_zero(target.return_type)
                    )?;
                }
                let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent)?;
                if target.is_compiled() {
                    write!(self.out, "{pad}_st = tachyon_fn_{}(cx, TACHYON_VAL_UNDEFINED", target.id.0)?;
                    for (arg_v, _) in evaluated.iter().take(target.params.len()) {
                        write!(self.out, ", {arg_v}")?;
                    }
                    if target.return_type != ValType::None {
                        write!(self.out, ", &{dst}")?;
                    }
                    writeln!(self.out, ");")?;
                } else {
                    // Fallback function: look up on global and call via tachyon_call
                    let fname = target.name.as_deref().unwrap_or("");
                    let callee_v = self.fresh_tmp("fbcallee");
                    writeln!(self.out, "{pad}uint64_t {callee_v} = TACHYON_VAL_UNDEFINED;")?;
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_get_global(cx, TACHYON_ABI_STR(\"{fname}\"), &{callee_v});"
                    )?;
                    self.emit_err_jump(ctx, indent)?;
                    let mut boxed_args = Vec::new();
                    for (arg_v, ty) in &evaluated {
                        boxed_args.push(self.emit_coerce(ctx, arg_v, *ty, ValType::JsVal, indent)?);
                    }
                    let raw_res = self.fresh_tmp("fbres");
                    writeln!(self.out, "{pad}uint64_t {raw_res} = TACHYON_VAL_UNDEFINED;")?;
                    if boxed_args.is_empty() {
                        writeln!(
                            self.out,
                            "{pad}_st = tachyon_call(cx, {callee_v}, TACHYON_VAL_UNDEFINED, NULL, 0U, &{raw_res});"
                        )?;
                    } else {
                        let arr_v = self.fresh_tmp("fbargs");
                        writeln!(
                            self.out,
                            "{pad}uint64_t {arr_v}[{}] = {{ {} }};",
                            boxed_args.len(),
                            boxed_args.join(", ")
                        )?;
                        writeln!(
                            self.out,
                            "{pad}_st = tachyon_call(cx, {callee_v}, TACHYON_VAL_UNDEFINED, {arr_v}, {}U, &{raw_res});",
                            boxed_args.len()
                        )?;
                    }
                    self.emit_err_jump(ctx, indent)?;
                    if target.return_type != ValType::None {
                        let c = self.emit_coerce(ctx, &raw_res, ValType::JsVal, target.return_type, indent)?;
                        writeln!(self.out, "{pad}{dst} = {c};")?;
                    }
                }
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                if expr.ty == ValType::None {
                    Ok("0".to_owned())
                } else {
                    self.emit_coerce(ctx, &dst, target.return_type, expr.ty, indent)
                }
            }
            ExprKind::CallDynamic { callee, this_arg, args, is_new, safepoint } => {
                // Fast path for single-argument `str.charCodeAt(idx)`: skip wrapper boxing + prototype lookup.
                if !*is_new
                    && args.len() == 1
                    && let Some(this_expr) = this_arg
                    && let ExprKind::PropGet { object, key: PropKey::Named(sid), .. } = &callee.kind
                    && self.module.strings.get(sid.0 as usize).map(String::as_str) == Some("charCodeAt")
                    && object.as_ref() == this_expr.as_ref()
                {
                    let saved_temps = ctx.active_temp_roots.len();
                    let rv = self.emit_expr(ctx, this_expr, indent)?;
                    let rbox = self.emit_coerce(ctx, &rv, this_expr.ty, ValType::JsVal, indent)?;
                    self.push_temp_root(ctx, &rbox, indent)?;
                    let av = self.emit_expr(ctx, &args[0], indent)?;
                    let abox = self.emit_box_jsval(ctx, &av, &args[0], indent)?;
                    self.push_temp_root(ctx, &abox, indent)?;
                    self.restore_temp_roots(ctx, saved_temps, indent)?;
                    let dst = self.fresh_tmp("cc");
                    writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                    let mark = self.emit_root_enter(ctx, *safepoint, &[rbox.clone(), abox.clone()], indent)?;
                    writeln!(self.out, "{pad}_st = tachyon_str_char_code_at(cx, {rbox}, {abox}, &{dst});")?;
                    self.emit_root_exit(ctx, mark, indent)?;
                    self.emit_err_jump(ctx, indent)?;
                    return self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent);
                }

                // Fast path for `arr.filter / map / reduce / forEach(inline_closure)`:
                // expands into a direct C loop invoking `tachyon_fn_N` with zero Rust<->C callback round-trips.
                if !*is_new
                    && let Some(this_expr) = this_arg
                    && let ExprKind::PropGet { object, key: PropKey::Named(sid), .. } = &callee.kind
                    && object.as_ref() == this_expr.as_ref()
                    && let Some(method_name) = self.module.strings.get(sid.0 as usize).map(String::as_str)
                    && let Some((method_id, is_reduce)) = match (method_name, args.len()) {
                        ("filter", 1) => Some((0u32, false)),
                        ("map", 1) => Some((1u32, false)),
                        ("reduce", 2) => Some((2u32, true)),
                        ("forEach", 1) => Some((3u32, false)),
                        _ => None,
                    }
                    // An effectful initial value must run after method lookup.
                    && (!is_reduce || matches!(&args[1].kind, ExprKind::Const(_) | ExprKind::Local(_))
                        || matches!(&args[1].kind, ExprKind::Convert { arg, .. } if matches!(arg.kind, ExprKind::Const(_))))
                    && let ExprKind::MakeClosure { func: cb_fn_id, captures, .. } = &args[0].kind
                    && let Some(cb_fn) = self.module.functions.get(cb_fn_id.0 as usize)
                    && cb_fn.is_compiled()
                {
                    let saved_temps = ctx.active_temp_roots.len();
                    let rv = self.emit_expr(ctx, this_expr, indent)?;
                    let rbox = self.emit_coerce(ctx, &rv, this_expr.ty, ValType::JsVal, indent)?;
                    self.push_temp_root(ctx, &rbox, indent)?;
                    let mut cap_vals = Vec::with_capacity(captures.len());
                    for c in captures {
                        let cv = self.emit_expr(ctx, c, indent)?;
                        let cb = self.emit_box_jsval(ctx, &cv, c, indent)?;
                        self.push_temp_root(ctx, &cb, indent)?;
                        cap_vals.push(cb);
                    }
                    let init_box = if is_reduce {
                        let iv = self.emit_expr(ctx, &args[1], indent)?;
                        let ib = self.emit_box_jsval(ctx, &iv, &args[1], indent)?;
                        self.push_temp_root(ctx, &ib, indent)?;
                        Some(ib)
                    } else {
                        None
                    };
                    let dst = self.fresh_tmp("hm");
                    writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                    let mbuf = self.fresh_tmp("mbuf");
                    let mlen = self.fresh_tmp("mlen");
                    writeln!(self.out, "{pad}uint64_t *{mbuf} = NULL;")?;
                    writeln!(self.out, "{pad}uint32_t {mlen} = 0U;")?;
                    writeln!(self.out, "{pad}if (__builtin_expect(tachyon_array_method_buf(cx, {rbox}, {method_id}U, &{mbuf}, &{mlen}), 1)) {{")?;
                    let p1 = "    ".repeat(indent + 1);
                    let p2 = "    ".repeat(indent + 2);
                    // Allocate output array or initialize accumulator
                    let acc_var = self.fresh_tmp("macc");
                    let env_var = self.fresh_tmp("menv");
                    let prev_env = self.fresh_tmp("mprenv");
                    writeln!(self.out, "{p1}uint64_t {acc_var} = {};", init_box.as_deref().unwrap_or("TACHYON_VAL_UNDEFINED"))?;
                    writeln!(self.out, "{p1}uint64_t {env_var} = TACHYON_VAL_UNDEFINED;")?;
                    let inner_saved = ctx.active_temp_roots.len();
                    self.push_temp_root(ctx, &acc_var, indent + 1)?;
                    if method_id == 0 {
                        writeln!(self.out, "{p1}_st = tachyon_new_array(cx, NULL, 0U, &{dst});")?;
                        self.emit_err_jump(ctx, indent + 1)?;
                    } else if method_id == 1 {
                        writeln!(self.out, "{p1}_st = tachyon_new_array_sized(cx, {mlen}, &{dst});")?;
                        self.emit_err_jump(ctx, indent + 1)?;
                    }
                    self.push_temp_root(ctx, &dst, indent + 1)?;
                    if !cap_vals.is_empty() {
                        let carr = self.fresh_tmp("mcaps");
                        writeln!(self.out, "{p1}uint64_t {carr}[{}] = {{ {} }};", cap_vals.len(), cap_vals.join(", "))?;
                        writeln!(self.out, "{p1}_st = tachyon_make_env(cx, {carr}, {}U, &{env_var});", cap_vals.len())?;
                        self.emit_err_jump(ctx, indent + 1)?;
                        self.push_temp_root(ctx, &env_var, indent + 1)?;
                        writeln!(self.out, "{p1}uint32_t {prev_env} = tachyon_swap_env_raw(cx, (uint32_t){env_var});")?;
                    } else {
                        writeln!(self.out, "{p1}uint32_t {prev_env} = tachyon_swap_env_raw(cx, 0xFFFFFFFFU);")?;
                    }
                    let on_error = ctx.catch_targets.last().map(String::as_str).unwrap_or("L_fn_err").to_owned();
                    let mi = self.fresh_tmp("mi");
                    let mel = self.fresh_tmp("mel");
                    writeln!(self.out, "{p1}for (uint32_t {mi} = 0U; {mi} < {mlen}; {mi}++) {{")?;
                    writeln!(self.out, "{p2}uint64_t {mel} = TACHYON_VAL_UNDEFINED;")?;
                    writeln!(self.out, "{p2}if (__builtin_expect(!tachyon_elem_get_fast(cx, {rbox}, {mi}, &{mel}), 0)) {{")?;
                    writeln!(self.out, "{p2}    _st = tachyon_get_elem(cx, {rbox}, tachyon_box_u32({mi}), &{mel});")?;
                    writeln!(self.out, "{p2}    if (_st != TACHYON_ABI_STATUS_OK) {{ tachyon_swap_env_raw(cx, {prev_env}); goto {on_error}; }}")?;
                    writeln!(self.out, "{p2}}}")?;
                    let loop_saved = ctx.active_temp_roots.len();
                    self.push_temp_root(ctx, &mel, indent + 2)?;
                    // Build callback argument list matching cb_fn's direct C signature
                    let mut cb_args = Vec::with_capacity(cb_fn.params.len());
                    for (pi, &pid) in cb_fn.params.iter().enumerate() {
                        let pty = cb_fn.locals[pid.0 as usize].ty;
                        let raw_arg = if is_reduce {
                            match pi {
                                0 => acc_var.clone(),
                                1 => mel.clone(),
                                2 => format!("tachyon_box_u32({mi})"),
                                3 => rbox.clone(),
                                _ => "TACHYON_VAL_UNDEFINED".to_owned(),
                            }
                        } else {
                            match pi {
                                0 => mel.clone(),
                                1 => format!("tachyon_box_u32({mi})"),
                                2 => rbox.clone(),
                                _ => "TACHYON_VAL_UNDEFINED".to_owned(),
                            }
                        };
                        let coerced = self.emit_coerce(ctx, &raw_arg, ValType::JsVal, pty, indent + 2)?;
                        cb_args.push(coerced);
                    }
                    let cb_ret = self.fresh_tmp("mres");
                    if cb_fn.return_type != ValType::None {
                        writeln!(self.out, "{p2}{} {cb_ret} = {};", c_type(cb_fn.return_type), c_zero(cb_fn.return_type))?;
                    }
                    write!(self.out, "{p2}_st = tachyon_fn_{}(cx, TACHYON_VAL_UNDEFINED", cb_fn_id.0)?;
                    for a in &cb_args {
                        write!(self.out, ", {a}")?;
                    }
                    if cb_fn.return_type != ValType::None {
                        write!(self.out, ", &{cb_ret}")?;
                    }
                    writeln!(self.out, ");")?;
                    writeln!(self.out, "{p2}if (_st != TACHYON_ABI_STATUS_OK) {{ tachyon_swap_env_raw(cx, {prev_env}); goto {on_error}; }}")?;
                    if method_id == 0 {
                        // filter
                        let cond_expr = if cb_fn.return_type == ValType::None {
                            "0".to_owned()
                        } else {
                            self.emit_truthy(ctx, &cb_ret, cb_fn.return_type, indent + 2)?
                        };
                        writeln!(self.out, "{p2}if ({cond_expr}) {{")?;
                        writeln!(self.out, "{p2}    if (__builtin_expect(!tachyon_array_push1_fast(cx, {dst}, {mel}, NULL), 0)) {{")?;
                        writeln!(self.out, "{p2}        _st = tachyon_array_push1(cx, {dst}, {mel}, NULL);")?;
                        writeln!(self.out, "{p2}        if (_st != TACHYON_ABI_STATUS_OK) {{ tachyon_swap_env_raw(cx, {prev_env}); goto {on_error}; }}")?;
                        writeln!(self.out, "{p2}    }}")?;
                        writeln!(self.out, "{p2}}}")?;
                    } else if method_id == 1 {
                        // map
                        let mval = if cb_fn.return_type == ValType::None {
                            "TACHYON_VAL_UNDEFINED".to_owned()
                        } else {
                            self.emit_coerce(ctx, &cb_ret, cb_fn.return_type, ValType::JsVal, indent + 2)?
                        };
                        writeln!(self.out, "{p2}if (__builtin_expect(!tachyon_elem_set_fast(cx, {dst}, {mi}, {mval}), 0)) {{")?;
                        writeln!(self.out, "{p2}    _st = tachyon_set_elem(cx, {dst}, tachyon_box_u32({mi}), {mval});")?;
                        writeln!(self.out, "{p2}    if (_st != TACHYON_ABI_STATUS_OK) {{ tachyon_swap_env_raw(cx, {prev_env}); goto {on_error}; }}")?;
                        writeln!(self.out, "{p2}}}")?;
                    } else if method_id == 2 {
                        // reduce
                        let mval = if cb_fn.return_type == ValType::None {
                            "TACHYON_VAL_UNDEFINED".to_owned()
                        } else {
                            self.emit_coerce(ctx, &cb_ret, cb_fn.return_type, ValType::JsVal, indent + 2)?
                        };
                        writeln!(self.out, "{p2}{acc_var} = {mval};")?;
                        // Update the shadow root slot holding acc_var!
                        if let Some(acc_slot) = ctx.active_temp_roots.iter().position(|r| r == &acc_var) {
                            writeln!(self.out, "{p2}_rslots[{}] = {acc_var};", ctx.fixed_root_slots + acc_slot)?;
                        }
                    }
                    self.restore_temp_roots(ctx, loop_saved, indent + 2)?;
                    writeln!(self.out, "{p1}}}")?;
                    writeln!(self.out, "{p1}tachyon_swap_env_raw(cx, {prev_env});")?;
                    if method_id == 2 {
                        writeln!(self.out, "{p1}{dst} = {acc_var};")?;
                    }
                    self.restore_temp_roots(ctx, inner_saved, indent + 1)?;
                    writeln!(self.out, "{pad}}} else {{")?;
                    // Fallback path: construct closure, look up method, call generically
                    let fb_fn = self.fresh_tmp("mcb");
                    writeln!(self.out, "{p1}uint64_t {fb_fn} = TACHYON_VAL_UNDEFINED;")?;
                    if cap_vals.is_empty() {
                        writeln!(self.out, "{p1}_st = tachyon_make_closure(cx, (const void *)(uintptr_t)tachyon_entry_{}, NULL, 0U, &{fb_fn});", cb_fn_id.0)?;
                    } else {
                        let carr = self.fresh_tmp("mcaps_fb");
                        writeln!(self.out, "{p1}uint64_t {carr}[{}] = {{ {} }};", cap_vals.len(), cap_vals.join(", "))?;
                        writeln!(self.out, "{p1}_st = tachyon_make_closure(cx, (const void *)(uintptr_t)tachyon_entry_{}, {carr}, {}U, &{fb_fn});", cb_fn_id.0, cap_vals.len())?;
                    }
                    self.emit_err_jump(ctx, indent + 1)?;
                    let fb_saved = ctx.active_temp_roots.len();
                    self.push_temp_root(ctx, &fb_fn, indent + 1)?;
                    let fb_prop = self.fresh_tmp("mprop");
                    let fb_ic = self.fresh_ic();
                    writeln!(self.out, "{p1}uint64_t {fb_prop} = TACHYON_VAL_UNDEFINED;")?;
                    writeln!(self.out, "{p1}static TachyonPropIC _ic_{fb_ic} = TACHYON_PROP_IC_INIT;")?;
                    writeln!(self.out, "{p1}_st = tachyon_prop_get_shared(cx, {rbox}, tachyon_str_{}, &_ic_{fb_ic}, &{fb_prop});", sid.0)?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    self.push_temp_root(ctx, &fb_prop, indent + 1)?;
                    if let Some(ref ib) = init_box {
                        let cargs = self.fresh_tmp("mcargs");
                        writeln!(self.out, "{p1}uint64_t {cargs}[2] = {{ {fb_fn}, {ib} }};")?;
                        writeln!(self.out, "{p1}_st = tachyon_call(cx, {fb_prop}, {rbox}, {cargs}, 2U, &{dst});")?;
                    } else {
                        let cargs = self.fresh_tmp("mcargs");
                        writeln!(self.out, "{p1}uint64_t {cargs}[1] = {{ {fb_fn} }};")?;
                        writeln!(self.out, "{p1}_st = tachyon_call(cx, {fb_prop}, {rbox}, {cargs}, 1U, &{dst});")?;
                    }
                    self.restore_temp_roots(ctx, fb_saved, indent + 1)?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    writeln!(self.out, "{pad}}}")?;
                    self.restore_temp_roots(ctx, saved_temps, indent)?;
                    self.emit_refresh_fast_arrays(ctx, indent)?;
                    return self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent);
                }

                // Fast path for single-argument `obj.push(val)`: skip prototype lookup + generic call.
                if !*is_new
                    && args.len() == 1
                    && let Some(this_expr) = this_arg
                    && let ExprKind::PropGet { object, key: PropKey::Named(sid), .. } = &callee.kind
                    && self.module.strings.get(sid.0 as usize).map(String::as_str) == Some("push")
                    && object.as_ref() == this_expr.as_ref()
                {
                    let saved_temps = ctx.active_temp_roots.len();
                    let rv = self.emit_expr(ctx, this_expr, indent)?;
                    let rbox = self.emit_coerce(ctx, &rv, this_expr.ty, ValType::JsVal, indent)?;
                    self.push_temp_root(ctx, &rbox, indent)?;
                    let av = self.emit_expr(ctx, &args[0], indent)?;
                    let abox = self.emit_box_jsval(ctx, &av, &args[0], indent)?;
                    self.push_temp_root(ctx, &abox, indent)?;
                    self.restore_temp_roots(ctx, saved_temps, indent)?;
                    let dst = self.fresh_tmp("push");
                    writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                    writeln!(self.out, "{pad}if (__builtin_expect(!tachyon_array_push1_fast(cx, {rbox}, {abox}, &{dst}), 0)) {{")?;
                    let mark = self.emit_root_enter(ctx, *safepoint, &[rbox.clone(), abox.clone()], indent + 1)?;
                    writeln!(self.out, "{pad}    _st = tachyon_array_push1(cx, {rbox}, {abox}, &{dst});")?;
                    self.emit_root_exit(ctx, mark, indent + 1)?;
                    self.emit_err_jump(ctx, indent + 1)?;
                    self.emit_refresh_fast_arrays(ctx, indent + 1)?;
                    writeln!(self.out, "{pad}}}")?;
                    return self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent);
                }
                let mut extra_roots = Vec::new();
                let saved_temps = ctx.active_temp_roots.len();
                let this_box = if let Some(t) = this_arg {
                    let tv = self.emit_expr(ctx, t, indent)?;
                    let tb = self.emit_coerce(ctx, &tv, t.ty, ValType::JsVal, indent)?;
                    self.push_temp_root(ctx, &tb, indent)?;
                    extra_roots.push(tb.clone());
                    tb
                } else {
                    "TACHYON_VAL_UNDEFINED".to_owned()
                };
                let cv = if let ExprKind::PropGet { object, key: PropKey::Named(sid), .. } = &callee.kind
                    && this_arg.as_deref() == Some(object.as_ref())
                {
                    let dst = self.fresh_tmp("method");
                    let ic = self.fresh_ic();
                    writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                    writeln!(self.out, "{pad}static TachyonPropIC _ic_{ic} = TACHYON_PROP_IC_INIT;")?;
                    writeln!(self.out, "{pad}_st = tachyon_prop_get_shared(cx, {this_box}, tachyon_str_{}, &_ic_{ic}, &{dst});", sid.0)?;
                    self.emit_err_jump(ctx, indent)?;
                    dst
                } else {
                    self.emit_expr(ctx, callee, indent)?
                };
                let callee_box = self.emit_coerce(ctx, &cv, callee.ty, ValType::JsVal, indent)?;
                self.push_temp_root(ctx, &callee_box, indent)?;
                extra_roots.push(callee_box.clone());
                let mut boxed_args = Vec::with_capacity(args.len());
                for a in args {
                    let av = self.emit_expr(ctx, a, indent)?;
                    let ab = self.emit_box_jsval(ctx, &av, a, indent)?;
                    self.push_temp_root(ctx, &ab, indent)?;
                    extra_roots.push(ab.clone());
                    boxed_args.push(ab);
                }
                self.restore_temp_roots(ctx, saved_temps, indent)?;
                let dst = self.fresh_tmp("dcall");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent)?;
                if boxed_args.is_empty() {
                    if *is_new {
                        writeln!(self.out, "{pad}_st = tachyon_construct(cx, {callee_box}, NULL, 0U, &{dst});")?;
                    } else {
                        writeln!(self.out, "{pad}_st = tachyon_call_cached(cx, {callee_box}, {this_box}, NULL, 0U, &{dst});")?;
                    }
                } else {
                    let arr_v = self.fresh_tmp("cargs");
                    writeln!(
                        self.out,
                        "{pad}uint64_t {arr_v}[{}] = {{ {} }};",
                        boxed_args.len(),
                        boxed_args.join(", ")
                    )?;
                    if *is_new {
                        writeln!(
                            self.out,
                            "{pad}_st = tachyon_construct(cx, {callee_box}, {arr_v}, {}U, &{dst});",
                            boxed_args.len()
                        )?;
                    } else {
                        writeln!(
                            self.out,
                            "{pad}_st = tachyon_call_cached(cx, {callee_box}, {this_box}, {arr_v}, {}U, &{dst});",
                            boxed_args.len()
                        )?;
                    }
                }
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                self.emit_coerce(ctx, &dst, ValType::JsVal, expr.ty, indent)
            }
            ExprKind::CallAbi { symbol, args, safepoint } => {
                let sym = &self.module.abi_symbols[symbol.0 as usize];
                let mut vals = Vec::with_capacity(args.len());
                let mut extra_roots = Vec::new();
                for a in args {
                    let v = self.emit_expr(ctx, a, indent)?;
                    if a.ty == ValType::JsVal {
                        extra_roots.push(v.clone());
                    }
                    vals.push(v);
                }
                let dst = self.fresh_tmp("abi");
                let mark = self.emit_root_enter(ctx, *safepoint, &extra_roots, indent)?;
                if sym.return_type == ValType::None {
                    writeln!(self.out, "{pad}{}({});", sym.name, vals.join(", "))?;
                } else {
                    writeln!(
                        self.out,
                        "{pad}{} {dst} = {}({});",
                        c_type(sym.return_type),
                        sym.name,
                        vals.join(", ")
                    )?;
                }
                self.emit_root_exit(ctx, mark, indent)?;
                Ok(dst)
            }
            ExprKind::MakeClosure { func, captures, safepoint } => {
                let mut cap_vals = Vec::with_capacity(captures.len());
                let saved_temps = ctx.active_temp_roots.len();
                for c in captures {
                    let v = self.emit_expr(ctx, c, indent)?;
                    let vb = self.emit_box_jsval(ctx, &v, c, indent)?;
                    self.push_temp_root(ctx, &vb, indent)?;
                    cap_vals.push(vb);
                }
                self.restore_temp_roots(ctx, saved_temps, indent)?;
                let dst = self.fresh_tmp("clos");
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                let mark = self.emit_root_enter(ctx, *safepoint, &cap_vals, indent)?;
                if cap_vals.is_empty() {
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_make_closure(cx, (const void *)(uintptr_t)tachyon_entry_{}, NULL, 0U, &{dst});",
                        func.0
                    )?;
                } else {
                    let arr_v = self.fresh_tmp("caps");
                    writeln!(
                        self.out,
                        "{pad}uint64_t {arr_v}[{}] = {{ {} }};",
                        cap_vals.len(),
                        cap_vals.join(", ")
                    )?;
                    writeln!(
                        self.out,
                        "{pad}_st = tachyon_make_closure(cx, (const void *)(uintptr_t)tachyon_entry_{}, {arr_v}, {}U, &{dst});",
                        func.0,
                        cap_vals.len()
                    )?;
                }
                self.emit_root_exit(ctx, mark, indent)?;
                self.emit_err_jump(ctx, indent)?;
                Ok(dst)
            }
        }
    }

    fn emit_typed_array_load(
        &mut self,
        ptr_var: &str,
        idx_var: &str,
        tk: TypedArrayKind,
        indent: usize,
    ) -> Result<String, CBackendError> {
        let pad = "    ".repeat(indent);
        let dst = self.fresh_tmp("taload");
        match tk {
            TypedArrayKind::Int8 => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((const int8_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((const uint8_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Int16 => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((const int16_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Uint16 => writeln!(self.out, "{pad}int32_t {dst} = (int32_t)((const uint16_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Int32 => writeln!(self.out, "{pad}int32_t {dst} = ((const int32_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Uint32 => writeln!(self.out, "{pad}uint32_t {dst} = ((const uint32_t *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Float32 => writeln!(self.out, "{pad}double {dst} = (double)((const float *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::Float64 => writeln!(self.out, "{pad}double {dst} = ((const double *){ptr_var})[(uint32_t){idx_var}];")?,
            TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64 => writeln!(self.out, "{pad}double {dst} = 0.0;")?,
        }
        Ok(dst)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_typed_array_store(
        &mut self,
        ctx: &mut FnEmitCtx<'a>,
        ptr_var: &str,
        idx_var: &str,
        val_var: &str,
        val_ty: ValType,
        tk: TypedArrayKind,
        indent: usize,
    ) -> Result<(), CBackendError> {
        let pad = "    ".repeat(indent);
        match tk {
            TypedArrayKind::Int8 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::I32, indent)?;
                writeln!(self.out, "{pad}((int8_t *){ptr_var})[(uint32_t){idx_var}] = (int8_t)({v});")?;
            }
            TypedArrayKind::Uint8 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::I32, indent)?;
                writeln!(self.out, "{pad}((uint8_t *){ptr_var})[(uint32_t){idx_var}] = (uint8_t)({v});")?;
            }
            TypedArrayKind::Uint8Clamped => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::F64, indent)?;
                writeln!(self.out, "{pad}double _cl = ({v}); uint8_t _cv = isnan(_cl) || _cl <= 0.0 ? 0U : (_cl >= 255.0 ? 255U : (uint8_t)lrint(_cl));")?;
                writeln!(self.out, "{pad}((uint8_t *){ptr_var})[(uint32_t){idx_var}] = _cv;")?;
            }
            TypedArrayKind::Int16 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::I32, indent)?;
                writeln!(self.out, "{pad}((int16_t *){ptr_var})[(uint32_t){idx_var}] = (int16_t)({v});")?;
            }
            TypedArrayKind::Uint16 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::I32, indent)?;
                writeln!(self.out, "{pad}((uint16_t *){ptr_var})[(uint32_t){idx_var}] = (uint16_t)({v});")?;
            }
            TypedArrayKind::Int32 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::I32, indent)?;
                writeln!(self.out, "{pad}((int32_t *){ptr_var})[(uint32_t){idx_var}] = ({v});")?;
            }
            TypedArrayKind::Uint32 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::U32, indent)?;
                writeln!(self.out, "{pad}((uint32_t *){ptr_var})[(uint32_t){idx_var}] = ({v});")?;
            }
            TypedArrayKind::Float32 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::F64, indent)?;
                writeln!(self.out, "{pad}((float *){ptr_var})[(uint32_t){idx_var}] = (float)({v});")?;
            }
            TypedArrayKind::Float64 => {
                let v = self.emit_coerce(ctx, val_var, val_ty, ValType::F64, indent)?;
                writeln!(self.out, "{pad}((double *){ptr_var})[(uint32_t){idx_var}] = ({v});")?;
            }
            TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64 => {}
        }
        Ok(())
    }

    fn emit_truthy(
        &mut self,
        _ctx: &mut FnEmitCtx<'_>,
        val: &str,
        ty: ValType,
        indent: usize,
    ) -> Result<String, CBackendError> {
        let pad = "    ".repeat(indent);
        match ty {
            ValType::I32 | ValType::U32 => Ok(format!("(({val}) != 0)")),
            ValType::F64 => Ok(format!("(({val}) != 0.0 && !isnan({val}))")),
            ValType::JsVal => {
                let dst = self.fresh_tmp("tr");
                writeln!(self.out, "{pad}int32_t {dst} = tachyon_truthy_fast(cx, {val});")?;
                Ok(dst)
            }
            ValType::Ptr => Ok(format!("(({val}) != NULL)")),
            ValType::None => Ok("0".to_owned()),
        }
    }

    fn emit_strict_eq(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        lhs: &str,
        lty: ValType,
        rhs: &str,
        rty: ValType,
        indent: usize,
    ) -> Result<String, CBackendError> {
        let pad = "    ".repeat(indent);
        let dst = self.fresh_tmp("seq");
        if lty == ValType::I32 && rty == ValType::I32 {
            writeln!(self.out, "{pad}int32_t {dst} = (({lhs}) == ({rhs})) ? 1 : 0;")?;
        } else if lty.is_numeric() && rty.is_numeric() {
            let lf = self.emit_coerce(ctx, lhs, lty, ValType::F64, indent)?;
            let rf = self.emit_coerce(ctx, rhs, rty, ValType::F64, indent)?;
            writeln!(self.out, "{pad}int32_t {dst} = (({lf}) == ({rf})) ? 1 : 0;")?;
        } else {
            let lb = self.emit_coerce(ctx, lhs, lty, ValType::JsVal, indent)?;
            let rb = self.emit_coerce(ctx, rhs, rty, ValType::JsVal, indent)?;
            writeln!(self.out, "{pad}bool {dst} = false;")?;
            writeln!(self.out, "{pad}if (!tachyon_eq_num_fast({lb}, {rb}, &{dst})) {dst} = tachyon_strict_eq(cx, {lb}, {rb});")?;
        }
        Ok(dst)
    }

    fn emit_box_jsval(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        val: &str,
        expr: &Expr,
        indent: usize,
    ) -> Result<String, CBackendError> {
        if expr.ty == ValType::I32 && is_bool_expr(expr) {
            let pad = "    ".repeat(indent);
            let dst = self.fresh_tmp("c");
            writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_bool({val});")?;
            ctx.non_heap_temps.insert(dst.clone());
            return Ok(dst);
        }
        self.emit_coerce(ctx, val, expr.ty, ValType::JsVal, indent)
    }

    fn emit_coerce(
        &mut self,
        ctx: &mut FnEmitCtx<'_>,
        val: &str,
        from: ValType,
        to: ValType,
        indent: usize,
    ) -> Result<String, CBackendError> {
        if from == to || to == ValType::None {
            return Ok(val.to_owned());
        }
        let pad = "    ".repeat(indent);
        let dst = self.fresh_tmp("c");
        match (from, to) {
            (ValType::I32, ValType::F64) | (ValType::U32, ValType::F64) => {
                writeln!(self.out, "{pad}double {dst} = (double)({val});")?;
            }
            (ValType::F64, ValType::I32) => {
                writeln!(self.out, "{pad}int32_t {dst} = tachyon_to_i32({val});")?;
            }
            (ValType::F64, ValType::U32) => {
                writeln!(self.out, "{pad}uint32_t {dst} = tachyon_to_u32({val});")?;
            }
            (ValType::I32, ValType::U32) => {
                writeln!(self.out, "{pad}uint32_t {dst} = (uint32_t)({val});")?;
            }
            (ValType::U32, ValType::I32) => {
                writeln!(self.out, "{pad}int32_t {dst} = (int32_t)({val});")?;
            }
            (ValType::I32, ValType::JsVal) => {
                writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_i32({val});")?;
                ctx.non_heap_temps.insert(dst.clone());
            }
            (ValType::U32, ValType::JsVal) => {
                writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_u32({val});")?;
                ctx.non_heap_temps.insert(dst.clone());
            }
            (ValType::F64, ValType::JsVal) => {
                writeln!(self.out, "{pad}uint64_t {dst} = tachyon_box_f64({val});")?;
                ctx.non_heap_temps.insert(dst.clone());
            }
            (ValType::JsVal, ValType::I32) => {
                writeln!(self.out, "{pad}int32_t {dst} = tachyon_unbox_i32_fast(cx, {val}, &_st);")?;
                self.emit_err_jump(ctx, indent)?;
            }
            (ValType::JsVal, ValType::U32) => {
                writeln!(self.out, "{pad}uint32_t {dst} = (uint32_t)tachyon_unbox_i32_fast(cx, {val}, &_st);")?;
                self.emit_err_jump(ctx, indent)?;
            }
            (ValType::JsVal, ValType::F64) => {
                writeln!(self.out, "{pad}double {dst} = tachyon_unbox_f64_fast(cx, {val}, &_st);")?;
                self.emit_err_jump(ctx, indent)?;
            }
            (ValType::None, ValType::JsVal) => {
                writeln!(self.out, "{pad}uint64_t {dst} = TACHYON_VAL_UNDEFINED;")?;
                ctx.non_heap_temps.insert(dst.clone());
            }
            (ValType::None, ValType::I32) => {
                writeln!(self.out, "{pad}int32_t {dst} = 0;")?;
            }
            (ValType::None, ValType::F64) => {
                writeln!(self.out, "{pad}double {dst} = NAN;")?;
            }
            _ => return Ok(val.to_owned()),
        }
        Ok(dst)
    }

    fn find_shape_slot(&self, shape_id: ShapeDescId, key: StringId) -> Option<u32> {
        let desc = self.module.shapes.get(shape_id.0 as usize)?;
        desc.keys.iter().position(|k| *k == key).map(|i| i as u32)
    }

    fn emit_main_harness(&mut self, uses_hybrid_fallback: bool) -> Result<(), CBackendError> {
        writeln!(self.out, "\n/* Standalone Linux native entry harness */")?;
        let fallback_src = self.config.fallback_js_source.as_deref().unwrap_or("");
        let escaped = escape_c_bytes(fallback_src.as_bytes());
        writeln!(
            self.out,
            "static const uint8_t tachyon_fallback_src_bytes[] = \"{escaped}\";"
        )?;
        writeln!(
            self.out,
            "static const TachyonAbiStr_t tachyon_fallback_src = {{ tachyon_fallback_src_bytes, {}U }};",
            fallback_src.len()
        )?;

        // Emit named compiled function bindings for hybrid interpreter <-> AOT dispatch
        let mut bindings = Vec::new();
        for f in &self.module.functions {
            if f.is_compiled()
                && let Some(name) = &f.name
                && name != "<entry>"
            {
                bindings.push((f.id, name.as_str()));
            }
        }
        if bindings.is_empty() {
            writeln!(self.out, "static const TachyonAbiFuncBinding_t *tachyon_func_bindings = NULL;")?;
        } else {
            writeln!(self.out, "static const TachyonAbiFuncBinding_t tachyon_func_bindings[{}] = {{", bindings.len())?;
            for (fid, name) in &bindings {
                let esc = escape_c_bytes(name.as_bytes());
                writeln!(
                    self.out,
                    "    {{ {{ (const uint8_t *)\"{esc}\", {}U }}, (const void *)(uintptr_t)tachyon_entry_{} }},",
                    name.len(),
                    fid.0
                )?;
            }
            writeln!(self.out, "}};" )?;
        }

        let entry_ptr = match self.module.entry_function {
            Some(eid) if self.module.functions[eid.0 as usize].is_compiled() => {
                format!("(const void *)(uintptr_t)tachyon_entry_{}", eid.0)
            }
            _ => "NULL".to_owned(),
        };

        writeln!(self.out, "int main(void) {{")?;
        writeln!(self.out, "    void *rt = tachyon_rt_new(TACHYON_GC_STRESS_INTERVAL);")?;
        writeln!(self.out, "    if (!rt) return 1;")?;
        writeln!(self.out, "    uint64_t out_val = TACHYON_VAL_UNDEFINED;")?;
        writeln!(
            self.out,
            "    int32_t rc = tachyon_rt_run_main(rt, {entry_ptr}, tachyon_fallback_src, tachyon_func_bindings, {}U, {}, &out_val);",
            bindings.len(),
            i32::from(uses_hybrid_fallback)
        )?;
        writeln!(self.out, "    tachyon_rt_free(rt);")?;
        writeln!(self.out, "    return (int)rc;")?;
        writeln!(self.out, "}}")?;
        Ok(())
    }
}

fn c_type(ty: ValType) -> &'static str {
    match ty {
        ValType::None => "void",
        ValType::I32 => "int32_t",
        ValType::U32 => "uint32_t",
        ValType::F64 => "double",
        ValType::JsVal => "uint64_t",
        ValType::Ptr => "void *",
    }
}

fn c_zero(ty: ValType) -> &'static str {
    match ty {
        ValType::None => "0",
        ValType::I32 => "0",
        ValType::U32 => "0U",
        ValType::F64 => "0.0",
        ValType::JsVal => "TACHYON_VAL_UNDEFINED",
        ValType::Ptr => "NULL",
    }
}

fn fmt_c_f64(v: f64) -> String {
    if v.is_nan() {
        "((double)NAN)".to_owned()
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            "((double)INFINITY)".to_owned()
        } else {
            "(-((double)INFINITY))".to_owned()
        }
    } else if v == 0.0 && v.is_sign_negative() {
        "(-0.0)".to_owned()
    } else {
        let s = format!("{v:.17e}");
        format!("({s})")
    }
}

fn escape_c_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 8);
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7E => out.push(b as char),
            _ => {
                // Split hex escape with string literal concatenation so following hex digits are not eaten.
                let _ = write!(out, "\\x{b:02x}\"\"");
            }
        }
    }
    out
}

fn find_target(stack: &[(Option<LabelId>, String)], label: Option<LabelId>) -> Option<String> {
    match label {
        None => stack.last().map(|(_, s)| s.clone()),
        Some(l) => stack.iter().rev().find(|(lbl, _)| *lbl == Some(l)).map(|(_, s)| s.clone()),
    }
}

fn typed_array_ctor_name(kind: TypedArrayKind) -> &'static str {
    match kind {
        TypedArrayKind::Int8 => "Int8Array",
        TypedArrayKind::Uint8 => "Uint8Array",
        TypedArrayKind::Uint8Clamped => "Uint8ClampedArray",
        TypedArrayKind::Int16 => "Int16Array",
        TypedArrayKind::Uint16 => "Uint16Array",
        TypedArrayKind::Int32 => "Int32Array",
        TypedArrayKind::Uint32 => "Uint32Array",
        TypedArrayKind::Float32 => "Float32Array",
        TypedArrayKind::Float64 => "Float64Array",
        TypedArrayKind::BigInt64 => "BigInt64Array",
        TypedArrayKind::BigUint64 => "BigUint64Array",
    }
}

fn typed_array_val_type(kind: TypedArrayKind) -> ValType {
    match kind {
        TypedArrayKind::Int8
        | TypedArrayKind::Uint8
        | TypedArrayKind::Uint8Clamped
        | TypedArrayKind::Int16
        | TypedArrayKind::Uint16
        | TypedArrayKind::Int32 => ValType::I32,
        TypedArrayKind::Uint32 => ValType::U32,
        TypedArrayKind::Float32 | TypedArrayKind::Float64 => ValType::F64,
        TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64 => ValType::JsVal,
    }
}

/// Finds `JsVal` local containers (dense Arrays or TypedArrays) accessed via `ElemGet` / `ElemSet`
/// inside a loop that contains no calls and does not reassign those locals, enabling fast/slow
/// dual-body loop buffer hoisting.
fn find_hoistable_containers(
    func: &AotFunction,
    cond: Option<&Expr>,
    body: &[Stmt],
    update: Option<&[Stmt]>,
) -> Vec<(LocalId, Option<TypedArrayKind>)> {
    // If the loop body or condition may call into JS/runtime (which could resize or detach buffers),
    // skip hoisting.
    let has_call = cond.is_some_and(expr_may_call)
        || body.iter().any(stmt_may_call)
        || update.is_some_and(|u| u.iter().any(stmt_may_call));
    if has_call {
        return Vec::new();
    }
    let mut reassigned = HashSet::new();
    let mut containers: Vec<(LocalId, Option<TypedArrayKind>)> = Vec::new();
    let mut seen = HashSet::new();
    if let Some(c) = cond {
        collect_containers_expr(c, &mut containers, &mut seen);
    }
    collect_containers_stmts(body, &mut reassigned, &mut containers, &mut seen);
    if let Some(u) = update {
        collect_containers_stmts(u, &mut reassigned, &mut containers, &mut seen);
    }
    containers
        .into_iter()
        .filter(|(lid, tk)| {
            !reassigned.contains(lid)
                && func.locals.get(lid.0 as usize).is_some_and(|l| l.ty == ValType::JsVal)
                && !matches!(tk, Some(TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64))
        })
        .take(8)
        .collect()
}

fn expr_may_call(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::CallDirect { .. }
        | ExprKind::CallDynamic { .. }
        | ExprKind::CallAbi { .. }
        | ExprKind::NewObj { .. }
        | ExprKind::NewArray { .. }
        | ExprKind::NewTypedArray { .. }
        | ExprKind::MakeClosure { .. } => true,
        ExprKind::Binary { op, lhs, rhs, .. } => {
            (op.may_call()
                && !matches!(
                    op,
                    BinOp::JsAdd
                        | BinOp::JsEq
                        | BinOp::JsLt
                        | BinOp::JsLe
                        | BinOp::JsGt
                        | BinOp::JsGe
                ))
                || expr_may_call(lhs)
                || expr_may_call(rhs)
        }
        ExprKind::Unary { op, arg, .. } => {
            (op.may_call() && !matches!(op, UnOp::JsToNumber)) || expr_may_call(arg)
        }
        ExprKind::Convert { arg, .. } => expr_may_call(arg),
        ExprKind::Select { cond, then_expr, else_expr } => {
            expr_may_call(cond) || expr_may_call(then_expr) || expr_may_call(else_expr)
        }
        ExprKind::PropGet { object, key, .. } => {
            expr_may_call(object) || matches!(key, PropKey::Computed(k) if expr_may_call(k))
        }
        ExprKind::ElemGet { container, index, .. } => expr_may_call(container) || expr_may_call(index),
        ExprKind::LenGet { container } => expr_may_call(container),
        _ => false,
    }
}

fn stmt_may_call(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Expr(e) | StmtKind::AssignLocal { value: e, .. } | StmtKind::AssignUpvalue { value: e, .. } => {
            expr_may_call(e)
        }
        StmtKind::AssignGlobal { .. } | StmtKind::Throw { .. } | StmtKind::Try { .. } => true,
        StmtKind::PropSet { object, key, value, .. } => {
            expr_may_call(object)
                || matches!(key, PropKey::Computed(k) if expr_may_call(k))
                || expr_may_call(value)
        }
        StmtKind::ElemSet { container, index, value, .. } => {
            expr_may_call(container) || expr_may_call(index) || expr_may_call(value)
        }
        StmtKind::Block { body, .. } => body.iter().any(stmt_may_call),
        StmtKind::If { cond, then_body, else_body } => {
            expr_may_call(cond)
                || then_body.iter().any(stmt_may_call)
                || else_body.as_ref().is_some_and(|eb| eb.iter().any(stmt_may_call))
        }
        StmtKind::Loop { cond, update, body, .. } => {
            cond.as_ref().is_some_and(expr_may_call)
                || body.iter().any(stmt_may_call)
                || update.as_ref().is_some_and(|u| u.iter().any(stmt_may_call))
        }
        StmtKind::Switch { subject, cases, default_body, .. } => {
            expr_may_call(subject)
                || cases.iter().any(|c| expr_may_call(&c.test) || c.body.iter().any(stmt_may_call))
                || default_body.as_ref().is_some_and(|d| d.iter().any(stmt_may_call))
        }
        StmtKind::Return { value } => value.as_ref().is_some_and(expr_may_call),
        StmtKind::Break { .. } | StmtKind::Continue { .. } => false,
    }
}

fn collect_containers_stmts(
    stmts: &[Stmt],
    reassigned: &mut HashSet<LocalId>,
    out: &mut Vec<(LocalId, Option<TypedArrayKind>)>,
    seen: &mut HashSet<LocalId>,
) {
    for s in stmts {
        match &s.kind {
            StmtKind::Expr(e) | StmtKind::AssignUpvalue { value: e, .. } => {
                collect_containers_expr(e, out, seen);
            }
            StmtKind::AssignLocal { local, value } => {
                reassigned.insert(*local);
                collect_containers_expr(value, out, seen);
            }
            StmtKind::ElemSet { container, index, value, typed, .. } => {
                if let ExprKind::Local(lid) = container.kind && seen.insert(lid) {
                    out.push((lid, *typed));
                }
                collect_containers_expr(index, out, seen);
                collect_containers_expr(value, out, seen);
            }
            StmtKind::PropSet { object, key, value, .. } => {
                collect_containers_expr(object, out, seen);
                if let PropKey::Computed(k) = key {
                    collect_containers_expr(k, out, seen);
                }
                collect_containers_expr(value, out, seen);
            }
            StmtKind::Block { body, .. } => collect_containers_stmts(body, reassigned, out, seen),
            StmtKind::If { cond, then_body, else_body } => {
                collect_containers_expr(cond, out, seen);
                collect_containers_stmts(then_body, reassigned, out, seen);
                if let Some(eb) = else_body {
                    collect_containers_stmts(eb, reassigned, out, seen);
                }
            }
            StmtKind::Loop { cond, update, body, .. } => {
                if let Some(c) = cond {
                    collect_containers_expr(c, out, seen);
                }
                collect_containers_stmts(body, reassigned, out, seen);
                if let Some(u) = update {
                    collect_containers_stmts(u, reassigned, out, seen);
                }
            }
            StmtKind::Switch { subject, cases, default_body, .. } => {
                collect_containers_expr(subject, out, seen);
                for c in cases {
                    collect_containers_expr(&c.test, out, seen);
                    collect_containers_stmts(&c.body, reassigned, out, seen);
                }
                if let Some(d) = default_body {
                    collect_containers_stmts(d, reassigned, out, seen);
                }
            }
            StmtKind::Return { value } => {
                if let Some(v) = value {
                    collect_containers_expr(v, out, seen);
                }
            }
            _ => {}
        }
    }
}

fn collect_containers_expr(
    expr: &Expr,
    out: &mut Vec<(LocalId, Option<TypedArrayKind>)>,
    seen: &mut HashSet<LocalId>,
) {
    match &expr.kind {
        ExprKind::ElemGet { container, index, typed, .. } => {
            if let ExprKind::Local(lid) = container.kind && seen.insert(lid) {
                out.push((lid, *typed));
            }
            collect_containers_expr(index, out, seen);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_containers_expr(lhs, out, seen);
            collect_containers_expr(rhs, out, seen);
        }
        ExprKind::Unary { arg, .. } | ExprKind::Convert { arg, .. } => {
            collect_containers_expr(arg, out, seen);
        }
        ExprKind::Select { cond, then_expr, else_expr } => {
            collect_containers_expr(cond, out, seen);
            collect_containers_expr(then_expr, out, seen);
            collect_containers_expr(else_expr, out, seen);
        }
        ExprKind::PropGet { object, key, .. } => {
            collect_containers_expr(object, out, seen);
            if let PropKey::Computed(k) = key {
                collect_containers_expr(k, out, seen);
            }
        }
        _ => {}
    }
}

fn is_bool_expr(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Const(ConstLit::Bool(_)) => true,
        ExprKind::Unary {
            op: UnOp::Not | UnOp::JsTruthy,
            ..
        } => true,
        ExprKind::Binary {
            op:
                BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge
                | BinOp::JsEq
                | BinOp::JsStrictEq
                | BinOp::JsLt
                | BinOp::JsLe
                | BinOp::JsGt
                | BinOp::JsGe,
            ..
        } => true,
        ExprKind::Convert {
            op: ConvertOp::UnboxBool,
            ..
        } => true,
        ExprKind::Select {
            then_expr,
            else_expr,
            ..
        } => is_bool_expr(then_expr) && is_bool_expr(else_expr),
        _ => false,
    }
}

fn stmts_use_this(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_uses_this)
}

fn stmt_uses_this(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Expr(e)
        | StmtKind::AssignLocal { value: e, .. }
        | StmtKind::AssignGlobal { value: e, .. }
        | StmtKind::AssignUpvalue { value: e, .. }
        | StmtKind::Throw { value: e, .. } => expr_uses_this(e),
        StmtKind::PropSet { object, key, value, .. } => {
            expr_uses_this(object)
                || matches!(key, PropKey::Computed(k) if expr_uses_this(k))
                || expr_uses_this(value)
        }
        StmtKind::ElemSet { container, index, value, .. } => {
            expr_uses_this(container) || expr_uses_this(index) || expr_uses_this(value)
        }
        StmtKind::Block { body, .. } => stmts_use_this(body),
        StmtKind::If { cond, then_body, else_body } => {
            expr_uses_this(cond)
                || stmts_use_this(then_body)
                || else_body.as_deref().is_some_and(stmts_use_this)
        }
        StmtKind::Loop { cond, update, body, .. } => {
            cond.as_ref().is_some_and(expr_uses_this)
                || stmts_use_this(body)
                || update.as_deref().is_some_and(stmts_use_this)
        }
        StmtKind::Switch { subject, cases, default_body, .. } => {
            expr_uses_this(subject)
                || cases.iter().any(|c| expr_uses_this(&c.test) || stmts_use_this(&c.body))
                || default_body.as_deref().is_some_and(stmts_use_this)
        }
        StmtKind::Return { value } => value.as_ref().is_some_and(expr_uses_this),
        StmtKind::Try { try_body, catch_body, finally_body, .. } => {
            stmts_use_this(try_body)
                || catch_body.as_deref().is_some_and(stmts_use_this)
                || finally_body.as_deref().is_some_and(stmts_use_this)
        }
        StmtKind::Break { .. } | StmtKind::Continue { .. } => false,
    }
}

fn expr_uses_this(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::This => true,
        ExprKind::Const(_) | ExprKind::Local(_) | ExprKind::GlobalGet { .. } | ExprKind::UpvalueGet { .. } => false,
        ExprKind::Binary { lhs, rhs, .. } => expr_uses_this(lhs) || expr_uses_this(rhs),
        ExprKind::Unary { arg, .. } | ExprKind::Convert { arg, .. } | ExprKind::NewTypedArray { arg, .. } => expr_uses_this(arg),
        ExprKind::Select { cond, then_expr, else_expr } => {
            expr_uses_this(cond) || expr_uses_this(then_expr) || expr_uses_this(else_expr)
        }
        ExprKind::NewObj { values, .. } => values.iter().any(expr_uses_this),
        ExprKind::NewArray { elements, .. } => elements.iter().any(expr_uses_this),
        ExprKind::PropGet { object, key, .. } => {
            expr_uses_this(object) || matches!(key, PropKey::Computed(k) if expr_uses_this(k))
        }
        ExprKind::ElemGet { container, index, .. } => expr_uses_this(container) || expr_uses_this(index),
        ExprKind::LenGet { container } => expr_uses_this(container),
        ExprKind::CallDirect { args, .. } | ExprKind::CallAbi { args, .. } => args.iter().any(expr_uses_this),
        ExprKind::CallDynamic { callee, this_arg, args, .. } => {
            expr_uses_this(callee)
                || this_arg.as_deref().is_some_and(expr_uses_this)
                || args.iter().any(expr_uses_this)
        }
        ExprKind::MakeClosure { captures, .. } => captures.iter().any(expr_uses_this),
    }
}
