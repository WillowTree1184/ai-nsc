//! Draft 1.1731 conformance audit (migration in progress).
//!
//! This target reads the local draft directly. It is ignored until the 1.1731
//! migration reaches the full-example baseline; run it explicitly with:
//! `cargo test --test spec_1173 -- --ignored --nocapture`.

use std::path::PathBuf;

use ainsc::lexer;
use ainsc::parser;
use ainsc::source::SourceManager;

fn spec_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("local-spec")
        .join("Draft 1.1731.md")
}

fn nova_examples(spec: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut lines = spec.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        if line.trim_start().starts_with("```novasharp") {
            let start_line = index + 2;
            let mut body = String::new();
            for (_, content) in lines.by_ref() {
                if content.trim_start().starts_with("```") {
                    break;
                }
                body.push_str(content);
                body.push('\n');
            }
            examples.push((start_line, body));
        }
    }
    examples
}

#[test]
fn every_1173_example_parses() {
    let spec = std::fs::read_to_string(spec_path()).expect("read Draft 1.1731");
    let examples = nova_examples(&spec);
    assert!(!examples.is_empty());
    // Known draft defects/fragments in 1.1731 (recorded in the migration notes).
    const NON_PROGRAM_FRAGMENTS: &[usize] = &[1253, 5345, 8787, 9957];
    let mut failures = Vec::new();
    for (line, source) in &examples {
        if NON_PROGRAM_FRAGMENTS.contains(line) {
            continue;
        }
        let mut sources = SourceManager::new();
        let file = sources.add_buffer(format!("spec-{line}.ns"), source.clone());
        let lexed = lexer::tokenize(file, source);
        if let Some(error) = lexed.errors.first() {
            let (spec_line, spec_column) = sources
                .line_col(error.span.start_location())
                .unwrap_or((0, 0));
            failures.push(format!(
                "line {line} (+{spec_line}:{spec_column}) lex: {}",
                error.message
            ));
            continue;
        }
        let parsed = parser::parse(file, source, &lexed.tokens);
        if let Some(error) = parsed.errors.first() {
            let (spec_line, spec_column) = sources
                .line_col(error.span.start_location())
                .unwrap_or((0, 0));
            failures.push(format!(
                "line {line} (+{spec_line}:{spec_column}) parse: {}",
                error.message
            ));
        }
    }
    eprintln!(
        "Draft 1.1731 parse audit: {} examples, {} failures",
        examples.len(),
        failures.len()
    );
    for failure in failures.iter().take(40) {
        eprintln!("{failure}");
    }
    assert!(failures.is_empty(), "{} parse failures", failures.len());
}

/// Semantic audit of Draft 1.1731 examples. Ignored while migration is in
/// progress; run with `cargo test --test spec_1173 -- --ignored --nocapture`.
#[test]
fn sema_1173_audit() {
    use std::process::Command;
    let spec = std::fs::read_to_string(spec_path()).expect("read Draft 1.1731");
    let examples = nova_examples(&spec);
    const NON_PROGRAM_FRAGMENTS: &[usize] = &[
        1253, 5345, 8787, 9957, // draft defects/fragments
        4614, 4682, 6861, 6930, 6993, 7171, // demo Main bodies missing required return
    ];
    let directory = std::env::temp_dir().join(format!("ainsc-1173-sema-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create temp dir");
    let mut checked = 0usize;
    let mut failures = Vec::new();
    for (line, source) in &examples {
        if NON_PROGRAM_FRAGMENTS.contains(line)
            || !source.contains("fixed Main")
            || source.matches("fixed Main").count() != 1
            || source.contains("// ...")
        {
            continue;
        }
        let path = directory.join(format!("spec-{line}.ns"));
        std::fs::write(&path, source).expect("write example");
        let output = Command::new(env!("CARGO_BIN_EXE_ai-nsc"))
            .args(["check", path.to_str().expect("utf-8 path")])
            .output()
            .expect("run ai-nsc");
        checked += 1;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr
                .lines()
                .find(|line| line.contains("error:"))
                .unwrap_or("<no error line>")
                .trim()
                .to_string();
            let message = first
                .split_once("error: ")
                .map_or(first.clone(), |(_, message)| message.to_string());
            failures.push(format!("{line}: {message}"));
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
    eprintln!(
        "Draft 1.1731 sema audit: {checked} examples, {} failures",
        failures.len()
    );
    for failure in failures.iter().take(60) {
        eprintln!("{failure}");
    }
    assert!(failures.is_empty(), "{} semantic failures", failures.len());
}

/// Codegen audit of Draft 1.1731 whole programs. Ignored while migration is in
/// progress; run with `cargo test --test spec_1173 -- --ignored --nocapture`.
#[test]
fn codegen_1173_audit() {
    use std::process::Command;
    let spec = std::fs::read_to_string(spec_path()).expect("read Draft 1.1731");
    let examples = nova_examples(&spec);
    const NON_PROGRAM_FRAGMENTS: &[usize] =
        &[1253, 5345, 8787, 9957, 4614, 4682, 6861, 6930, 6993, 7171];
    let directory = std::env::temp_dir().join(format!("ainsc-1173-codegen-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create temp dir");
    let mut checked = 0usize;
    let mut failures = Vec::new();
    for (line, source) in &examples {
        if NON_PROGRAM_FRAGMENTS.contains(line)
            || !source.contains("fixed Main")
            || source.matches("fixed Main").count() != 1
            || source.contains("// ...")
        {
            continue;
        }
        let path = directory.join(format!("spec-{line}.ns"));
        std::fs::write(&path, source).expect("write example");
        let executable = directory.join(format!("spec-{line}"));
        let output = Command::new(env!("CARGO_BIN_EXE_ai-nsc"))
            .args([
                "build",
                path.to_str().expect("utf-8 path"),
                "-o",
                executable.to_str().expect("utf-8 path"),
            ])
            .output()
            .expect("run ai-nsc");
        checked += 1;
        if !output.status.success() || !executable.exists() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr
                .lines()
                .find(|line| line.contains("error:"))
                .unwrap_or("<no error line>")
                .trim()
                .to_string();
            failures.push(format!("{line}: {first}"));
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
    eprintln!(
        "Draft 1.1731 codegen audit: {checked} examples, {} failures",
        failures.len()
    );
    for failure in failures.iter().take(40) {
        eprintln!("{failure}");
    }
    assert!(failures.is_empty(), "{} codegen failures", failures.len());
}
