//! The JIT's warmup cost (#121): `bench/README.md`'s two JIT tables are
//! reproduced by `bench/jit.sh`, never typed.
//!
//! Measuring needs minutes of quiet CPU, so it cannot run here. What can is
//! the half that keeps the tables honest: that they are exactly what
//! `bench/jit/results.tsv` renders to, and that the results hold every
//! yjit-bench program and every `bench/*.rb` in every mode measured, off,
//! tiered and forced among them.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `crates/spinel-cli` -> repo root.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/spinel-cli sits two levels below the root")
        .to_path_buf()
}

#[test]
fn the_tables_are_what_the_script_renders() {
    let out = Command::new("bash")
        .arg(repo_root().join("bench/jit.sh"))
        .arg("--check")
        .current_dir(repo_root())
        .output()
        .expect("bash runs");
    assert!(
        out.status.success(),
        "bench/jit.sh --check failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
