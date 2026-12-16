# Architecture

## Interpreter

The tachyon crate exposes the embedding API. Its compiler uses OXC syntax and semantic data for binding and scope information. The parser adapter emits stack instructions into an unlinked function tree. Register lowering maps operand positions to registers and spill slots before execution in tachyon-core.

The core stores eight-byte values and manages typed arenas with a nonmoving mark-and-sweep collector. Object shapes describe slot layout. Property access must account for prototypes and accessors. The tachyon-regexp crate handles regular expressions over UTF-16 code units.

## Native compilation

The tachyon-frontend crate collects source metadata before TypeScript transformation. The tachyon-aot crate lowers supported code into structured instructions and passes them to a backend. The C backend emits C11. A host compiler links the result against tachyon-abi.

Native functions use the same objects as the interpreter. Shape guards protect direct slot reads. A failed guard invokes the general property operation. Native shadow frames expose live values to the collector at allocation and call sites. Unsupported functions can run in the interpreter through the same dispatch path.

## Host boundaries

The native adapter provides system services. The browser adapter uses WebAssembly bindings. External C programs use tachyon-ffi handles, not internal arena indices. Neither C interface is a replacement for the other.
