# tachyon-abi

Internal `tachyon_abi_v1` C ABI over `tachyon-core` for AOT-compiled JavaScript functions.

Unlike `tachyon-ffi` (the external C embedder API with handle slot tables), `tachyon-abi`
passes raw 64-bit NaN-boxed `tachyon_core::Value` bit patterns directly and operates on
`tachyon_core::AotCx` (wrapping `NativeCx` / `Heap` + `Realm` + `RootStack`).

## Build & Header

```sh
rustup run 1.99.0 cargo build -p tachyon-abi
rustup run 1.99.0 cargo test -p tachyon-abi --features headers -- --exact generate_c_header --nocapture
```

## Static Link Smoke Test

```sh
cc -std=c11 -Wall -Wextra -Werror -ffp-contract=off \
  tachyon-abi/csrc/aot_kernels.c tachyon-abi/csrc/static_link_smoke.c \
  target/debug/libtachyon_abi.a -lm -lpthread -ldl -o /tmp/tachyon-abi-smoke
/tmp/tachyon-abi-smoke
```
