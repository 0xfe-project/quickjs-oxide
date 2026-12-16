# Command line

## Evaluate a script

The interpreter accepts an expression or a filename. Use --print-result for a script’s completion value. Use print inside the script for explicit output.

~~~sh
target/release/tachyon --print-result -e '21 * 2'
target/release/tachyon -e 'print("hello")'
target/release/tachyon --module examples/module-42.mjs
~~~

Use --script or --module to override source detection. The --std switch enables file helpers. Do not grant file access to untrusted scripts.

## Diagnostics

Use --disassemble with a file to inspect register code. Use --gc-stats and --memory-report to inspect a run. The --heap-cap-mib option limits the managed heap, not total process memory. See --help for feature-gated switches.
