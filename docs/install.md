# Build from source

## Prerequisites

Use a Linux x86-64 host with Git, rustup, a C11 compiler and a linker. The repository pins Rust 1.99.0. These commands use the default Cargo target directory.

~~~sh
git clone --branch tachyon https://github.com/0xfe-project/quickjs-oxide.git
cd quickjs-oxide
rustup toolchain install 1.99.0 --profile minimal
cargo build --locked --release -p tachyon-cli -p tachyon-aot -p tachyon-abi
target/release/tachyon --version
target/release/tachyon --print-result -e '6 * 7'
~~~

The last line prints 42. The interpreter is a standalone executable. The native compiler also reads headers and a static library from the workspace. Keep the checkout in place.

## Optional targets

Build the public C library with `cargo build --locked --release -p tachyon-ffi`. For Rust API documentation run `cargo doc --no-deps -p tachyon --open`.
