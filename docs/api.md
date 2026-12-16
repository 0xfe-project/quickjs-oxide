# Rust API

## Create a context

Use the tachyon and tachyon-host crates from the same checkout. A runtime owns managed values. A context supplies the execution environment. Evaluate an expression and match its completion value.

<!-- include: examples/embed.rs#imports -->

<!-- include: examples/embed.rs#first-eval -->

## Call a function

<!-- include: examples/embed.rs#call-function -->

## Handle exceptions

Distinguish a thrown JavaScript value from other runtime failures. The following excerpts come from the executable embed example.

<!-- include: examples/embed.rs#exception -->
