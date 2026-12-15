# tachyon-ffi

C ABI over the quickjs-oxide embedding API, written with
[`safer-ffi`](https://github.com/getditto/safer_ffi).

`include/tachyon.h` is generated from the exported items and checked in.
`libtachyon_ffi` builds as a `staticlib`, a `cdylib` and an `rlib`.

## Values

`TachyonVal` is 8 bytes, NaN-boxed:

| Bits | Meaning |
| --- | --- |
| below `0xFFF9_0000_0000_0000` | an `f64` (its IEEE-754 bits) |
| `0xFFF9` + `i32` | int32 |
| `0xFFFA` + 0..3 | `false`, `true`, `null`, `undefined` |
| `0xFFFB` + `u32` | slot index in the runtime's value table |

Every string, BigInt, symbol and object the C side receives is a slot the
runtime keeps until `tachyon_val_release`. A slot is also a root: the value
stays reachable across a collection while the slot is live.

`TachyonStr` is a borrowed byte view (`ptr`, `len`). `tachyon_cstr` and the
`TACHYON_CSTR(literal)` macro turn a NUL-terminated C string into one.

## Status

Every fallible entry returns `TachyonStatus`:

- `TACHYON_STATUS_OK` — completed; a result, when there is one, is in the out
  parameter.
- `TACHYON_STATUS_THREW` — a JavaScript exception; `tachyon_exception`
  takes it out of the runtime and returns it in a new slot. A syntax error is
  a `SyntaxError` the script threw, as in QuickJS.
- `TACHYON_STATUS_FAILED` — the call was rejected; `tachyon_error` returns
  its text.

## Entry points

| Area | Functions |
| --- | --- |
| runtime | `tachyon_runtime_new`, `tachyon_runtime_free`, `tachyon_gc`, `tachyon_heap_bytes`, `tachyon_gc_stats`, `tachyon_set_gc_stress`, `tachyon_set_gc_policy` |
| interrupt | `tachyon_interrupt_handle`, `tachyon_interrupt`, `tachyon_interrupt_clear`, `tachyon_interrupt_is_set`, `tachyon_interrupt_handle_free` |
| values | `tachyon_val_undefined`, `tachyon_val_null`, `tachyon_val_bool`, `tachyon_val_int32`, `tachyon_val_number`, `tachyon_val_release`, `tachyon_val_is_object`, `tachyon_val_is_array`, `tachyon_val_is_error`, `tachyon_val_is_callable`, `tachyon_val_is_constructor`, `tachyon_val_is_string`, `tachyon_val_is_undefined`, `tachyon_val_is_null` |
| accessors | `tachyon_val_int32_value`, `tachyon_val_number_value`, `tachyon_val_bool_value`, `tachyon_val_type_of`, `tachyon_val_type_of_bytes`, `tachyon_val_to_string`, `tachyon_val_strict_equal` |
| strings | `tachyon_cstr`, `tachyon_string_bytes`, `tachyon_string_length` |
| conversions | `tachyon_to_number`, `tachyon_to_string`, `tachyon_print_value` |
| objects | `tachyon_object_new`, `tachyon_object_get`, `tachyon_object_set`, `tachyon_object_delete`, `tachyon_object_has`, `tachyon_object_has_property`, `tachyon_object_prototype`, `tachyon_object_set_prototype`, `tachyon_object_own_keys`, `tachyon_global_object` |
| arrays | `tachyon_array_new`, `tachyon_array_length`, `tachyon_array_get`, `tachyon_array_set` |
| symbols | `tachyon_symbol_new`, `tachyon_symbol_description`, `tachyon_well_known_symbol` |
| errors | `tachyon_error_new`, `tachyon_error`, `tachyon_exception`, `tachyon_exception_clear` |
| calls | `tachyon_call`, `tachyon_construct` |
| scripts | `tachyon_eval`, `tachyon_compile`, `tachyon_execute`, `tachyon_script_free`, `tachyon_disassemble` |
| modules | `tachyon_module_compile`, `tachyon_module_execute`, `tachyon_module_free` |
| promises | `tachyon_promise_new`, `tachyon_promise_state`, `tachyon_has_pending_job`, `tachyon_run_jobs` |
| buffers | `tachyon_array_buffer_new`, `tachyon_array_buffer_bytes`, `tachyon_array_buffer_len`, `tachyon_array_buffer_write`, `tachyon_array_buffer_detach`, `tachyon_typed_array_new`, `tachyon_typed_array_view`, `tachyon_typed_array_element_size`, `tachyon_buffer_free`, `tachyon_string_free` |
| RegExp | `tachyon_regexp_compile`, `tachyon_regexp_exec`, `tachyon_regexp_free` |

## Building

```sh
cargo build -p tachyon-ffi --release
cargo test -p tachyon-ffi
```

`tachyon-ffi/tests/abi.rs` drives the same entries from Rust.

## Header generation

```sh
cargo test -p tachyon-ffi --features headers -- --exact generate_c_header --nocapture
```

## C smoke test

`csrc/smoke.c` compiles against `include/tachyon.h`, links
`libtachyon_ffi.a`, and exercises every area above:

```sh
cc -std=c11 -o /tmp/tachyon_smoke tachyon-ffi/csrc/smoke.c \
    target/release/libtachyon_ffi.a -lpthread -ldl -lm
/tmp/tachyon_smoke
```
