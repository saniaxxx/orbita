//! Repository policy checks and offline gates.
//!
//! The rules that used to live only in prose are executable here:
//! `cargo run -p xtask -- policy` fails on tracked Python/TS/JS, stale
//! architecture names, unsafe remote-control patterns, secrets and oversized
//! agent instructions. `cargo run -p xtask -- gates` runs fmt/clippy/test.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

const AGENT_FILES: &[&str] = &[
    "AGENTS.md",
    "README.md",
    "docs/spec.md",
    "docs/plan.md",
    "docs/state.md",
];
const FORBIDDEN_STACK_TERMS: &[&str] = &["hermes", "openclaw", "llama-hermes", "ct106", "ct110"];
const FORBIDDEN_EXTENSIONS: &[&str] = &[".py", ".ts", ".tsx", ".js", ".jsx"];
// The dashboard still ships a static asset; remove this allowlist when the
// panel is rewritten or retired.
const JS_ALLOWLIST: &[&str] = &["crates/orbita-dashboard/assets/app.js"];
const SECRET_MARKERS: &[&str] = &[
    "-----BEGIN PRIVATE KEY-----",
    "OPENCLAW_TOKEN=",
    "OUTBOUND_KEY=",
];

fn main() -> Result<()> {
    let command = std::env::args().nth(1).unwrap_or_default();
    match command.as_str() {
        "policy" => policy(),
        "gates" => gates(),
        other => bail!("usage: xtask <policy|gates>, got {other:?}"),
    }
}

fn gates() -> Result<()> {
    run("cargo", &["fmt", "--all", "--check"])?;
    run(
        "cargo",
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run("cargo", &["test", "--workspace"])
}

fn run(program: &str, arguments: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(arguments)
        .status()
        .with_context(|| format!("running {program} {}", arguments.join(" ")))?;
    if !status.success() {
        bail!("{program} {} failed with {status}", arguments.join(" "));
    }
    Ok(())
}

fn policy() -> Result<()> {
    let files = tracked_files()?;
    let mut errors = Vec::new();

    for file in &files {
        let lower = file.to_lowercase();
        if FORBIDDEN_EXTENSIONS
            .iter()
            .any(|extension| lower.ends_with(extension))
            && !JS_ALLOWLIST.contains(&file.as_str())
        {
            errors.push(format!("non-Rust source in git: {file}"));
        }
        if file
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("._"))
        {
            errors.push(format!("Apple metadata file in git: {file}"));
        }
        let content = match std::fs::read_to_string(file) {
            Ok(content) => content,
            Err(_) => continue,
        };
        let lower_content = content.to_lowercase();
        if file == "AGENTS.md" && content.len() > 1500 {
            errors.push(format!(
                "AGENTS.md is {} bytes; keep it ≤1500",
                content.len()
            ));
        }
        if AGENT_FILES.contains(&file.as_str()) {
            for term in FORBIDDEN_STACK_TERMS {
                if lower_content.contains(term) {
                    errors.push(format!("stale stack term {term:?} in {file}"));
                }
            }
        }
        if file.starts_with("deploy/")
            && (content.contains("pgrep") || content.contains("pkill -f"))
        {
            errors.push(format!("process-name control in {file}"));
        }
        for marker in SECRET_MARKERS {
            if content.contains(marker) {
                errors.push(format!("secret marker {marker:?} in {file}"));
            }
        }
    }

    for required in [
        "AGENTS.md",
        "docs/spec.md",
        "docs/plan.md",
        "docs/state.md",
        "deploy/systemd/orbita-station-adapter.service.d/60-agent.conf",
    ] {
        if !Path::new(required).exists() {
            errors.push(format!("required file missing: {required}"));
        }
    }

    if errors.is_empty() {
        println!("policy: ok ({} tracked files)", files.len());
        return Ok(());
    }
    for error in &errors {
        eprintln!("policy: {error}");
    }
    bail!("policy failed with {} issue(s)", errors.len())
}

fn tracked_files() -> Result<Vec<String>> {
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .output()
        .context("running git ls-files")?;
    if !output.status.success() {
        bail!("git ls-files failed");
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_extensions_are_detected() {
        assert!(FORBIDDEN_EXTENSIONS.iter().any(|e| "x/app.js".ends_with(e)));
        assert!(!FORBIDDEN_EXTENSIONS.iter().any(|e| "x/app.rs".ends_with(e)));
    }

    #[test]
    fn allowlist_is_exact() {
        assert!(JS_ALLOWLIST.contains(&"crates/orbita-dashboard/assets/app.js"));
        assert!(!JS_ALLOWLIST.contains(&"crates/orbita-dashboard/assets/app2.js"));
    }
}
