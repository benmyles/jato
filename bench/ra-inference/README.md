# An Axum route that rustc accepts and rust-analyzer marks E0282

`utoipa_axum::routes!` connects an HTTP handler to its method and its OpenAPI description. In a real application, rust-analyzer 1.100.0 reported “type annotations needed” for the last handler in a router. Rustc accepted it, including with all targets checked. Calling Axum's `post(handler)` directly reproduced the analyzer error. Its diagnostic displayed the application state correctly but left the generic parameter for the handler's extractor tuple unknown. [Macro documentation](https://docs.rs/utoipa-axum/latest/utoipa_axum/macro.routes.html)

The same error can be reproduced with a single Rust source file. The compiler has to infer the marker for an extractor by proving that a type containing several layers of `Arc` is `Send + Sync`. In an Axum fixture, 12 layers passed and 24 triggered E0282. The November 30 upstream analyzer also reported the error in the real application. Its trait solver limits recursion to 50. Raising that limit to 128 cleared the diagnostic, while adding `let _ = Vec::new();` still produced E0282 on the new line. The crate's own `recursion_limit` attribute did not change the result. [Pinned solver source](https://github.com/rust-lang/rust-analyzer/blob/ba291236b586462d48adc87b4744e1499f68212b/crates/hir-ty/src/next_solver/interner.rs#L1214-L1216)

## Reproduce with the stock toolchain

From the Jato checkout, create a disposable crate with the standard-library example.

```sh
project=$(mktemp -d)
cargo new --quiet --lib --name inference_depth --vcs none "$project/example"
cp bench/ra-inference/repro.rs "$project/example/src/lib.rs"
cd "$project/example"
jato diag src/lib.rs --json
```

With rust-analyzer 1.100.0, Jato 0.20.11 relays E0282 on `post(endpoint)`. Jato 0.20.12 checks the package with rustc and exits successfully. Add the following function to the file and run the same command again.

```rust
fn ambiguous() {
    let _ = Vec::new();
}
```

Rustc reports E0282 on the new line and Jato exits 1. Removing the function restores a clean result. If the analyzer already handles the original function, the initial query can finish without starting Cargo.

## What Jato checks

Jato asks Cargo which workspace packages own the affected files and checks their active targets, including tests. A successful artifact or its source dependency list identifies files that were compiled. Compiler diagnostics carry their actual source positions. A failure in another file still gives a failing command.

When the query uses unsaved editor text, Jato checks a private view of existing Rust files on Linux. Its mount namespace, target, and local cache are temporary. It needs an existing lockfile and permission to create the namespace. If Jato cannot verify a source view, the output marks the inference finding as unverified. When verification alone is incomplete, the command exits 2. Compiler failures and reported errors exit 1.
