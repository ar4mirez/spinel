//! `SPINEL_JIT=force` (#120) and `SPINEL_JIT=tiered` (#121): `spinel run`
//! compiles every body the first time it runs, or each once it has been
//! entered `SPINEL_JIT_THRESHOLD` times, and a program prints what it prints
//! without either. The fixture's methods each leave compiled code a
//! different way: at a send, an overflow into a Bignum, a non-fixnum
//! operand, a `NewArray` with six answers on the stack, an exception, a turn
//! check in a loop. That the JIT ran and how is `spinel-jit`'s own
//! differential test; this is the switch.

use std::path::Path;
use std::process::Command;

const SPINEL: &str = env!("CARGO_BIN_EXE_spinel");

/// What the fixture prints, and what `spinel` wrote to standard error, with
/// `env` set and the JIT's variables otherwise unset.
fn run_with(env: &[(&str, &str)]) -> (String, String) {
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jit/program.rb");
    let mut command = Command::new(SPINEL);
    command
        .arg(&program)
        .env_remove("SPINEL_JIT")
        .env_remove("SPINEL_JIT_THRESHOLD")
        .envs(env.iter().copied());
    let out = command.output().expect("spinel runs");
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "{env:?}\nstdout: {stdout}\nstderr: {stderr}"
    );
    (stdout, stderr)
}

fn run(jit: Option<&str>) -> String {
    match jit {
        Some(mode) => run_with(&[("SPINEL_JIT", mode)]).0,
        None => run_with(&[]).0,
    }
}

#[test]
fn a_program_prints_the_same_with_the_jit_forced() {
    let interpreted = run(None);
    assert!(
        interpreted.starts_with("2584\n1249975000\n4611686018427387904\n"),
        "{interpreted}"
    );
    assert_eq!(run(Some("force")), interpreted);
    // Only `force` and `tiered` turn it on; anything else is the
    // interpreter alone.
    assert_eq!(run(Some("1")), interpreted);
    assert_eq!(run(Some("on")), interpreted);
}

#[test]
fn a_program_prints_the_same_tiered_at_any_threshold() {
    let interpreted = run(None);
    // The default threshold, then one that compiles on first entry, one
    // that compiles mid-way through the fixture's loops and calls, and one
    // past every body's entries, which compiles nothing.
    let (stdout, stderr) = run_with(&[("SPINEL_JIT", "tiered")]);
    assert_eq!(stdout, interpreted);
    assert_eq!(stderr, "");
    for threshold in ["1", "2", "7", "100", "4294967295"] {
        let (stdout, stderr) = run_with(&[
            ("SPINEL_JIT", "tiered"),
            ("SPINEL_JIT_THRESHOLD", threshold),
        ]);
        assert_eq!(stdout, interpreted, "SPINEL_JIT_THRESHOLD={threshold}");
        assert_eq!(stderr, "", "SPINEL_JIT_THRESHOLD={threshold}");
    }
}

#[test]
fn a_threshold_that_is_not_a_whole_number_from_1_is_warned_about() {
    let interpreted = run(None);
    for threshold in ["0", "-3", "ten", "1.5", "4294967296", ""] {
        let (stdout, stderr) = run_with(&[
            ("SPINEL_JIT", "tiered"),
            ("SPINEL_JIT_THRESHOLD", threshold),
        ]);
        assert_eq!(stdout, interpreted, "SPINEL_JIT_THRESHOLD={threshold:?}");
        assert_eq!(
            stderr,
            format!(
                "spinel: warning: SPINEL_JIT_THRESHOLD={threshold} is not a whole number from 1 to 4294967295; using the default, 30\n"
            ),
        );
    }
    // The threshold means nothing unless the JIT is tiered.
    let (stdout, stderr) = run_with(&[("SPINEL_JIT_THRESHOLD", "ten")]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str()),
        (interpreted.as_str(), "")
    );
}
