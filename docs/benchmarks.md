# Benchmark native programs

## Reproduce the run

Install Node with TypeScript support and Bun on PATH. Build the release driver and ABI at the repository root.

~~~sh
cargo build --release --locked -p tachyon-abi -p tachyon-aot
node benches/tachyon/run_bench.mjs
~~~

The runner compiles 13 TypeScript files before timing. It runs each executable, Node and Bun three times. The median wall time in milliseconds includes process startup and excludes native compilation. The runner checks output equality and exits unsuccessfully on disagreement. Results go to /tmp/tachyon_bench_run/results.json.

## Compare revisions

Use separate checkouts, the same compiler flags and an idle host. Keep both sets of executables. Alternate which revision runs first. Record the runtime versions, CPU, median and individual samples. Compare stdout before interpreting a speed difference. Record fallback counts separately: a hybrid program measures both execution paths.
