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
| runtime | `tachyon_runtime_new`, `tachyon_runtime_free`, `tachyon_gc`, `tachyon_heap_bytes` |
| values | `tachyon_val_undefined`, `tachyon_val_null`, `tachyon_val_bool`, `tachyon_val_int32`, `tachyon_val_number`, `tachyon_val_release`, `tachyon_val_is_object`, `tachyon_val_is_callable`, `tachyon_val_is_undefined`, `tachyon_val_is_null`, `tachyon_val_int32_value`, `tachyon_val_number_value`, `tachyon_val_bool_value`, `tachyon_val_type_of`, `tachyon_val_type_of_bytes`, `tachyon_val_to_string`, `tachyon_val_strict_equal` |
| objects | `tachyon_object_new`, `tachyon_object_get`, `tachyon_object_set`, `tachyon_object_delete`, `tachyon_object_has`, `tachyon_array_new`, `tachyon_array_length`, `tachyon_global_object` |
| calls | `tachyon_call`, `tachyon_construct` |
| exceptions | `tachyon_exception`, `tachyon_exception_clear`, `tachyon_error` |
| scripts | `tachyon_eval`, `tachyon_compile`, `tachyon_execute`, `tachyon_script_free` |
| RegExp | `tachyon_regexp_compile`, `tachyon_regexp_exec`, `tachyon_regexp_free` |
| buffers | `tachyon_buffer_free`, `tachyon_string_free` |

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
`libtachyon_ffi.a`, and exercises evaluation, objects, arrays, calls,
exceptions, syntax errors, a RegExp and a collection:

```sh
cc -std=c11 -o /tmp/tachyon_smoke tachyon-ffi/csrc/smoke.c \
    target/release/libtachyon_ffi.a -lpthread -ldl -lm
/tmp/tachyon_smoke
```
