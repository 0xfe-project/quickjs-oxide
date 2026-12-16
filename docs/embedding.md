# Embed Tachyon

## Rust host

Run the complete example from the workspace root. It evaluates an expression, calls a JavaScript function and catches a thrown value.

~~~sh
cargo run --locked --example embed
~~~

Console helpers are explicit. The host decides which helpers a script can access.

<!-- include: examples/embed.rs#console -->

## C host

Include tachyon-ffi/include/tachyon.h. Build and run the C11 example on Linux:

~~~sh
cargo build --release --locked -p tachyon-ffi
cc -std=c11 -o /tmp/embed tachyon-ffi/csrc/smoke.c target/release/libtachyon_ffi.a -lpthread -ldl -lm
/tmp/embed
~~~

Create a runtime with tachyon_runtime_new. Check the status of each fallible operation before reading its output. For THREW, retrieve the thrown value with tachyon_exception. For FAILED, inspect tachyon_error.

## Ownership

A slot keeps a managed value alive until tachyon_val_release. Copying a slot number does not create another root. Release returned buffers with tachyon_buffer_free and compiled scripts with tachyon_script_free. End the runtime with tachyon_runtime_free. Do not pass a slot to another runtime or to the internal AOT ABI.
