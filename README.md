# Tachyon

**Run JavaScript in Rust. Compile JavaScript and TypeScript to native executables.**

[Website](https://tachyon.0xfe.tech/) · [Build from source](docs/install.md) · [Architecture](docs/architecture.md) · [Embedding](docs/embedding.md) · [Benchmarks](docs/benchmarks.md)

Tachyon has two command-line tools. `tachyon` evaluates JavaScript directly. `tachyonc` generates C11 and invokes a host compiler. Native and interpreted functions share objects, exceptions and a garbage collector. An embedder can also run the interpreter in a browser through WebAssembly.

## Try both paths

On Linux x86-64, install Git, rustup and a C11 toolchain. Run the following commands in this checkout. The workspace pins Rust 1.99.0.

~~~sh
rustup toolchain install 1.99.0 --profile minimal
cargo build --locked --release -p tachyon-cli -p tachyon-aot -p tachyon-abi

target/release/tachyon --print-result -e '[6, 7].reduce((a, b) => a * b)'
# 42

target/release/tachyonc benches/tachyon/fib.ts --release --emit-c /tmp/fib.c -o /tmp/fib
/tmp/fib
# fib 41461909 deep 200
~~~

The interpreter needs no C compiler at run time. The native driver needs the checkout, C headers and matching static library at compile time. Inspect `/tmp/fib.c` to see what runs natively. TypeScript transformation does not type-check a program. Some functions fall back to interpreted execution. Unsupported source can still fail during compilation.

## Embed in an application

The Rust interface returns a value or a runtime error. Install host helpers explicitly if scripts need console output or files.

~~~rust
use tachyon::engine::api::core::{Runtime, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new();
    let context = runtime.new_context()?;
    assert_eq!(context.eval("6 * 7")?, Value::Int(42));
    Ok(())
}
~~~

Run `cargo run --locked --example embed` for function calls and exceptions. C applications should include [tachyon.h](tachyon-ffi/include/tachyon.h) and link `libtachyon_ffi.a`. The [C example](tachyon-ffi/csrc/smoke.c) covers handle ownership. The generated compiler interface in `tachyon-abi` is internal.

## Find the implementation

| Area | Entry point | Guide |
| --- | --- | --- |
| Script and module execution | [tachyon-cli](apps/cli/) | [Command line](apps/web/docs/cli.md) |
| Source analysis and native generation | [tachyon-frontend](tachyon-frontend/), [tachyon-aot](tachyon-aot/) | [Compiler](docs/compiler.md) |
| Managed values, objects and collection | [tachyon-core](core/) | [Heap](docs/heap.md) |
| Host services and callbacks | [Rust API](src/engine/api/), [tachyon-ffi](tachyon-ffi/) | [Rust examples](docs/api.md) |
| Browser interpreter and interactive demo | [tachyon-web](apps/web/) | [Build the site](apps/web/docs/webassembly.md) |

## Verify a change

~~~sh
cargo test --locked --workspace --no-fail-fast
./scripts/web/test-doc-examples.sh
python3 scripts/checks/check-docs-current.py
~~~

The workspace includes differential fixtures and parser-depth tests. Known failures on this branch include diagnostic differences and stack exhaustion on deeply nested input. Do not rely on catching every stack overflow. The [Test262 archive](docs/test262.md) records earlier runs, not current compatibility. Use the [benchmark guide](docs/benchmarks.md) to compare native output with Node and Bun.

## License

Tachyon is distributed under the [MIT license](LICENSE). See [NOTICE](NOTICE) and [third-party licenses](LICENSES/) for original authors and attribution.
