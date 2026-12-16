# Compile a native program

## Generate C11

Build tachyon-aot and tachyon-abi in release mode first. The compiler uses the release static library only when passed the release flag.

~~~sh
target/release/tachyonc benches/tachyon/fib.ts --release --emit-js /tmp/fib.js --emit-c /tmp/fib.c -o /tmp/fib
/tmp/fib
~~~

Inspect the JavaScript to see the input after TypeScript transformation. Type annotations are not a runtime type check. Inspect the C file to see generated branches, value operations and calls to the internal ABI.

## Read the compiler report

The compiled and fallback counts describe functions, not call frequency. Hybrid output retains interpreter execution for unsupported functions. A parse or lowering error can still stop compilation. Retain the compiler’s floating-point flags, including -ffp-contract=off, when reproducing a build.

For collection testing, compile with --gc-stress=1. This changes execution cost. Do not compare that build to normal release timings.
