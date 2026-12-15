/* Hand-written C AOT kernels exercising tachyon_abi_v1.h */
#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include "../include/tachyon_abi_v1.h"

/* (a, b, cb) -> cb(a + b): tests JS -> C AOT -> tachyon_add -> tachyon_call -> JS */
TachyonAbiStatus_t c_aot_add_and_callback(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    if (argc < 3) {
        return TACHYON_ABI_STATUS_FALLBACK;
    }
    size_t mark = tachyon_root_mark(cx);
    uint64_t sum = TACHYON_VAL_UNDEFINED;
    TachyonAbiStatus_t st = tachyon_add(cx, args_ptr[0], args_ptr[1], &sum);
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }
    tachyon_root_push(cx, sum);
    uint64_t call_args[1] = { sum };
    uint64_t result = TACHYON_VAL_UNDEFINED;
    st = tachyon_call(cx, args_ptr[2], TACHYON_VAL_UNDEFINED, call_args, 1, &result);
    tachyon_root_truncate(cx, mark);
    if (st != TACHYON_ABI_STATUS_OK) {
        return st;
    }
    *out_val = result;
    return TACHYON_ABI_STATUS_OK;
}

/* Returns Fallback if argc < 2 or either arg is not numeric; else a * 10 + b */
TachyonAbiStatus_t c_aot_fallback_if_non_number(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)cx;
    (void)this_val;
    if (argc < 2) {
        return TACHYON_ABI_STATUS_FALLBACK;
    }
    double a = 0.0, b = 0.0;
    if (!tachyon_val_as_f64(args_ptr[0], &a) || !tachyon_val_as_f64(args_ptr[1], &b)) {
        return TACHYON_ABI_STATUS_FALLBACK;
    }
    *out_val = tachyon_val_from_f64(a * 10.0 + b);
    return TACHYON_ABI_STATUS_OK;
}

/* Throws a JS string "aot-boom" across the AOT -> JS boundary */
TachyonAbiStatus_t c_aot_throw_custom(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    (void)args_ptr;
    (void)argc;
    (void)out_val;
    uint64_t msg = TACHYON_VAL_UNDEFINED;
    const char *text = "aot-boom";
    TachyonAbiStatus_t st = tachyon_new_string(cx, (const uint8_t *)text, strlen(text), &msg);
    if (st != TACHYON_ABI_STATUS_OK) {
        return st;
    }
    return tachyon_throw(cx, msg);
}

/* Calls args[0]() and propagates any JS exception thrown by it */
TachyonAbiStatus_t c_aot_propagate_js_throw(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    if (argc < 1) {
        return TACHYON_ABI_STATUS_FALLBACK;
    }
    uint64_t res = TACHYON_VAL_UNDEFINED;
    TachyonAbiStatus_t st = tachyon_call(cx, args_ptr[0], TACHYON_VAL_UNDEFINED, NULL, 0, &res);
    if (st == TACHYON_ABI_STATUS_THREW) {
        if (!tachyon_has_exception(cx)) {
            return tachyon_throw(cx, tachyon_val_from_i32(-1));
        }
        return TACHYON_ABI_STATUS_THREW;
    }
    *out_val = res;
    return TACHYON_ABI_STATUS_OK;
}

/* Calls args[0](), catches its JS exception in C via tachyon_take_exception, returns it */
TachyonAbiStatus_t c_aot_catch_js_throw(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    if (argc < 1) {
        return TACHYON_ABI_STATUS_FALLBACK;
    }
    uint64_t res = TACHYON_VAL_UNDEFINED;
    TachyonAbiStatus_t st = tachyon_call(cx, args_ptr[0], TACHYON_VAL_UNDEFINED, NULL, 0, &res);
    if (st == TACHYON_ABI_STATUS_THREW && tachyon_has_exception(cx)) {
        *out_val = tachyon_take_exception(cx);
        return TACHYON_ABI_STATUS_OK;
    }
    *out_val = res;
    return st;
}

/* Allocates { x: 10, y: 20 }, tests shape guard, slot get/set, and slow get/set */
TachyonAbiStatus_t c_aot_shape_and_slots(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    (void)args_ptr;
    (void)argc;
    size_t mark = tachyon_root_mark(cx);

    TachyonAbiStr_t keys[2] = { TACHYON_ABI_STR("x"), TACHYON_ABI_STR("y") };
    uint64_t vals[2] = { tachyon_val_from_i32(10), tachyon_val_from_i32(20) };
    uint64_t obj = TACHYON_VAL_UNDEFINED;
    TachyonAbiStatus_t st = tachyon_new_object_lit(cx, keys, vals, 2, &obj);
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }
    tachyon_root_push(cx, obj);

    uint32_t shape = tachyon_obj_shape(cx, obj);
    if (shape == TACHYON_SHAPE_NONE) {
        tachyon_root_truncate(cx, mark);
        return tachyon_throw(cx, tachyon_val_from_i32(1));
    }
    uint64_t s0 = tachyon_obj_slot_get(cx, obj, 0);
    double d0 = 0.0;
    if (!tachyon_val_as_f64(s0, &d0) || d0 != 10.0) {
        tachyon_root_truncate(cx, mark);
        return tachyon_throw(cx, tachyon_val_from_i32(2));
    }
    if (!tachyon_obj_slot_set(cx, obj, 0, tachyon_val_from_i32(99))) {
        tachyon_root_truncate(cx, mark);
        return tachyon_throw(cx, tachyon_val_from_i32(3));
    }

    uint64_t key_z = TACHYON_VAL_UNDEFINED;
    st = tachyon_new_string(cx, (const uint8_t *)"z", 1, &key_z);
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }
    tachyon_root_push(cx, key_z);
    st = tachyon_set_prop(cx, obj, key_z, tachyon_val_from_i32(3));
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }
    uint64_t got_z = TACHYON_VAL_UNDEFINED;
    st = tachyon_get_prop(cx, obj, key_z, &got_z);
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }

    bool eq_ok = false;
    st = tachyon_eq(cx, got_z, tachyon_val_from_i32(3), &eq_ok);
    if (st != TACHYON_ABI_STATUS_OK || !eq_ok || !tachyon_strict_eq(cx, got_z, tachyon_val_from_i32(3))) {
        tachyon_root_truncate(cx, mark);
        return tachyon_throw(cx, tachyon_val_from_i32(4));
    }
    bool lt_ok = false;
    st = tachyon_cmp(cx, TACHYON_ABI_CMP_OP_LT, got_z, tachyon_obj_slot_get(cx, obj, 0), &lt_ok);
    if (st != TACHYON_ABI_STATUS_OK || !lt_ok) {
        tachyon_root_truncate(cx, mark);
        return tachyon_throw(cx, tachyon_val_from_i32(5));
    }

    tachyon_root_truncate(cx, mark);
    *out_val = obj;
    return TACHYON_ABI_STATUS_OK;
}

/* RootStack protection under gc-stress: allocate object, root it, churn allocations + GC, read back */
TachyonAbiStatus_t c_aot_root_stress(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    (void)args_ptr;
    (void)argc;
    size_t mark = tachyon_root_mark(cx);

    TachyonAbiStr_t keys[1] = { TACHYON_ABI_STR("v") };
    uint64_t vals[1] = { tachyon_val_from_i32(12345) };
    uint64_t kept = TACHYON_VAL_UNDEFINED;
    TachyonAbiStatus_t st = tachyon_new_object_lit(cx, keys, vals, 1, &kept);
    if (st != TACHYON_ABI_STATUS_OK) {
        tachyon_root_truncate(cx, mark);
        return st;
    }
    tachyon_root_push(cx, kept);

    for (int i = 0; i < 32; ++i) {
        uint64_t tmp = TACHYON_VAL_UNDEFINED;
        st = tachyon_new_string(cx, (const uint8_t *)"garbage-string-payload", 22, &tmp);
        if (st != TACHYON_ABI_STATUS_OK) {
            tachyon_root_truncate(cx, mark);
            return st;
        }
        uint64_t tmp_obj = TACHYON_VAL_UNDEFINED;
        uint64_t tmp_vals[1] = { tachyon_val_from_i32(i) };
        st = tachyon_new_object_lit(cx, keys, tmp_vals, 1, &tmp_obj);
        if (st != TACHYON_ABI_STATUS_OK) {
            tachyon_root_truncate(cx, mark);
            return st;
        }
        if ((i & 7) == 0) {
            tachyon_gc_collect(cx);
        }
    }
    tachyon_gc_collect(cx);

    uint64_t survived = tachyon_obj_slot_get(cx, kept, 0);
    tachyon_root_truncate(cx, mark);
    *out_val = survived;
    return TACHYON_ABI_STATUS_OK;
}

/* NaN and -0.0 preservation through tachyon_to_number / tachyon_val_from_f64 */
TachyonAbiStatus_t c_aot_echo_to_number(
    void *cx,
    uint64_t this_val,
    uint64_t const *args_ptr,
    size_t argc,
    uint64_t *out_val)
{
    (void)this_val;
    uint64_t input = argc > 0 ? args_ptr[0] : TACHYON_VAL_UNDEFINED;
    double n = 0.0;
    TachyonAbiStatus_t st = tachyon_to_number(cx, input, &n);
    if (st != TACHYON_ABI_STATUS_OK) {
        return st;
    }
    *out_val = tachyon_val_from_f64(n);
    return TACHYON_ABI_STATUS_OK;
}
