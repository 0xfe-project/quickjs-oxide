/* Verifies libtachyon_abi.a statically links cleanly with C11 and resolves all symbols. */
#include <math.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>

#include "../include/tachyon_abi_v1.h"

extern TachyonAbiStatus_t c_aot_add_and_callback(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_fallback_if_non_number(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_throw_custom(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_propagate_js_throw(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_catch_js_throw(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_shape_and_slots(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_root_stress(void *, uint64_t, uint64_t const *, size_t, uint64_t *);
extern TachyonAbiStatus_t c_aot_echo_to_number(void *, uint64_t, uint64_t const *, size_t, uint64_t *);

int main(void) {
    tachyon_aot_entry_fn entries[] = {
        c_aot_add_and_callback,
        c_aot_fallback_if_non_number,
        c_aot_throw_custom,
        c_aot_propagate_js_throw,
        c_aot_catch_js_throw,
        c_aot_shape_and_slots,
        c_aot_root_stress,
        c_aot_echo_to_number,
    };
    for (size_t i = 0; i < sizeof(entries) / sizeof(entries[0]); ++i) {
        if (entries[i] == NULL) {
            fprintf(stderr, "null entry %zu\n", i);
            return 1;
        }
    }

    uint64_t neg_zero = tachyon_val_from_f64(-0.0);
    double out = 1.0;
    if (!tachyon_val_as_f64(neg_zero, &out) || out != 0.0 || !signbit(out)) {
        fprintf(stderr, "negative zero lost sign bit\n");
        return 2;
    }

    uint64_t boxed_nan_bits = 0xFFFA000000000001ULL;
    double boxed_nan = 0.0;
    memcpy(&boxed_nan, &boxed_nan_bits, sizeof(double));
    uint64_t canonical = tachyon_val_from_f64(boxed_nan);
    if (canonical != 0x7FF8000000000000ULL) {
        fprintf(stderr, "boxed-range NaN was not canonicalized: 0x%llx\n", (unsigned long long)canonical);
        return 3;
    }

    uint64_t args[2] = { tachyon_val_from_i32(4), tachyon_val_from_i32(2) };
    uint64_t res = TACHYON_VAL_UNDEFINED;
    if (c_aot_fallback_if_non_number(NULL, TACHYON_VAL_UNDEFINED, args, 2, &res) != TACHYON_ABI_STATUS_OK) {
        fprintf(stderr, "fallback kernel failed on numbers\n");
        return 4;
    }
    if (!tachyon_val_as_f64(res, &out) || out != 42.0) {
        fprintf(stderr, "unexpected result: %f\n", out);
        return 5;
    }

    return 0;
}
