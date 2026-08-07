//! Build script: compile the C preprocessing shim only when the
//! `c-preprocess` feature is on. With the feature off (including all wasm
//! targets) no C code is compiled, keeping the build pure-Rust.

fn main() {
    if std::env::var("CARGO_FEATURE_C_PREPROCESS").is_ok() {
        cc::Build::new()
            .file("c/crypto_preprocess.c")
            .compile("crypto_preprocess");
    }
}
