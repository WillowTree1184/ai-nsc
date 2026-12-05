//! Explicit, ignored regressions for known Draft 1.1731 deviations.
//!
//! These tests document behavior the branch does not yet implement. They are
//! intentionally ignored so the gate stays green; see
//! `docs/1173-KNOWN-DEVIATIONS.md` for the inventory.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn write_program(source: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "ainsc-known-dev-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).expect("create temp dir");
    let path = directory.join("main.ns");
    std::fs::write(&path, source).expect("write program");
    path
}

fn run_program(source: &str) -> i32 {
    let path = write_program(source);
    let output = Command::new(env!("CARGO_BIN_EXE_ai-nsc"))
        .args(["run", path.to_str().expect("utf-8 path")])
        .output()
        .expect("run ai-nsc");
    let _ = std::fs::remove_dir_all(path.parent().expect("temp dir"));
    if output.status.success() {
        output.status.code().unwrap_or(0)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("error:"),
            "compilation failed:\n{stderr}\n--- program ---\n{source}"
        );
        output.status.code().unwrap_or(1)
    }
}

#[test]
#[ignore = "known deviation D1: float->decimal conversion currently produces at most 18 significant digits for decimal(16); correct IEEE 754 rounding needs 34"]
fn float_to_decimal128_is_correctly_rounded() {
    // Exact binary64 value of 0.1, rounded to decimal128 (34 significant
    // digits), is 0.1000000000000000055511151231257827. The current
    // conversion scales through an i64 coefficient and produces
    // 0.100000000000000006, so the comparison must currently fail.
    let source = "\
fixed Main: () integer(4)
{
    local f: float(8) = 0.1;
    local converted: decimal(16) = f as decimal(16);
    local exact: decimal(16) = 0.1000000000000000055511151231257827;
    if (converted == exact) { return 1; }
    return 0;
}";
    assert_eq!(run_program(source), 1);
}
