# An Axum route that rustc accepts and rust-analyzer marks E0282

`utoipa_axum::routes!` connects an HTTP handler to its method and its OpenAPI description. In a real application, rust-analyzer 1.100.0 reported “type annotations needed” for the last handler in a router. Rustc accepted it, including with all targets checked. Calling Axum's `post(handler)` directly reproduced the analyzer error. Its diagnostic displayed the application state correctly but left the generic parameter for the handler's extractor tuple unknown. [Macro documentation](https://docs.rs/utoipa-axum/latest/utoipa_axum/macro.routes.html)

The same error can be reproduced with a single Rust source file. The compiler has to infer the marker for an extractor by proving that a type containing several layers of `Arc` is `Send + Sync`. In an Axum fixture, 12 layers passed and 24 triggered E0282. The November 30 upstream analyzer also reported the error in the real application. Its trait solver limits recursion to 50. Raising that limit to 128 cleared the diagnostic, while adding `let _ = Vec::new();` still produced E0282 on the new line. The crate's own `recursion_limit` attribute did not change the result. [Pinned solver source](https://github.com/rust-lang/rust-analyzer/blob/ba291236b586462d48adc87b4744e1499f68212b/crates/hir-ty/src/next_solver/interner.rs#L1214-L1216)

## Check a saved file

`jato diag -p PACKAGE FILE` runs rustc for the package. This is available in Jato 0.20.11 and needs no setup. For live analyzer diagnostics on this case, Jato can use the optional patched executable below. The higher limit allows more work on deeply nested trait obligations. Validation covered the route, the small reproductions and a genuine inference error.

## Build and select the patched analyzer

From this Jato checkout on Linux, with Git and the stable Rust toolchain installed, run the following. The build uses the November 30, 2026 rust-analyzer release and a one-line patch.

```sh
(
  set -eu
  src=$(mktemp -d)
  git clone --quiet --depth 1 --branch 2026-11-30 https://github.com/rust-lang/rust-analyzer.git "$src"
  test "$(git -C "$src" rev-parse HEAD)" = ba291236b586462d48adc87b4744e1499f68212b
  git -C "$src" apply "$PWD/bench/ra-inference/solver-depth.patch"
  cd "$src"
  CARGO_TARGET_DIR="$src/target" cargo +stable build --locked --release -p rust-analyzer --bin rust-analyzer
  dest="$HOME/.local/lib/jato/rust-analyzer-ba29123-depth128"
  install -Dm755 "$src/target/release/rust-analyzer" "$dest/rust-analyzer"
  install -m644 "$src/LICENSE-APACHE" "$src/LICENSE-MIT" "$dest/"
)
```

Select it for a single query in the project you want to check, or export `JATO_RUST_ANALYZER` in the shell that starts your editor. Jato selects a separate backend for a different analyzer executable.

```sh
JATO_RUST_ANALYZER="$HOME/.local/lib/jato/rust-analyzer-ba29123-depth128/rust-analyzer" \
  jato diag path/to/file.rs
```

## Run the standard-library reproduction

From the Jato checkout, create a disposable crate. With the stock 1.100.0 analyzer the compiler check passes and the analyzer reports E0282 on `post(endpoint)`. The same file passes with the patched executable.

```sh
project=$(mktemp -d)
cargo new --quiet --lib --name inference_depth --vcs none "$project/example"
cp bench/ra-inference/repro.rs "$project/example/src/lib.rs"
cd "$project/example"
jato check
jato diag src/lib.rs
JATO_RUST_ANALYZER="$HOME/.local/lib/jato/rust-analyzer-ba29123-depth128/rust-analyzer" \
  jato diag src/lib.rs
```
