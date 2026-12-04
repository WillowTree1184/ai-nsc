//! Adversarial Draft 1.1731 cases derived from the draft's rules.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn write_program(source: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "ainsc-adv-{}-{}",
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
fn terminate_ends_a_non_void_function_without_return() {
    // §15.2: Terminate immediately terminates the program, so a non-void
    // function path ending in Terminate is not an error.
    assert_eq!(
        run_program(
            "\
fixed Main: () integer(4)
{
    Terminate(5);
}",
        ),
        5
    );
}

#[test]
fn address_taken_literals_have_unique_writable_storage() {
    // §2.7.1: each address-taken literal occurrence has its own writable
    // storage.
    let source = "\
fixed Main: () integer(4)
{
    local first: &integer(4) = &1;
    local second: &integer(4) = &1;
    *first = 5;
    if (*second != 1) { return 1; }
    *second = 7;
    if (*first != 5) { return 2; }
    return 0;
}";
    assert_eq!(run_program(source), 0);
}

#[test]
fn decimal_nan_is_not_equal_to_itself() {
    // §3.2: decimal comparison follows IEEE 754; NaN is unequal to everything,
    // including itself, while the derived != is true.
    let source = "\
fixed Main: () integer(4)
{
    local nan: decimal(16) = decimal(16).NotANumber;
    if (nan == nan) { return 1; }
    if (!(nan != nan)) { return 2; }
    return 0;
}";
    assert_eq!(run_program(source), 0);
}

#[test]
fn terminate_bypasses_catch_and_finally() {
    // §15.2: Terminate is not a trap exception and does not run finally.
    let source = "\
fixed Main: () integer(4)
{
    local score: integer(4) = 0;
    trap
    {
        Terminate(7);
    }
    catch wildcard
    {
        score += 1;
    }
    finally
    {
        score += 2;
    }
    return score;
}";
    assert_eq!(run_program(source), 7);
}
