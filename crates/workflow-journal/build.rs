//! Sets `BOBBY_BUILD_VERSION`, the version stamped on journal records.
//!
//! An optimized build from this repository's checkout reads
//! `<version>+<commit>`, with `-dirty` when its sources differ from that
//! commit. Any other build reads `<version>`: its commit is not known. Debug
//! builds stay out so a commit does not recompile every test binary.

use std::process::Command;

/// What the binaries are compiled from, relative to the repository root.
const SOURCES: [&str; 9] = [
    "Cargo.lock",
    "Cargo.toml",
    "crates",
    "docs/cdp-support.json",
    "rust-toolchain.toml",
    "scripts/vision-mlx/candidate_action_contract.json",
    "scripts/vision-mlx/selector_labels.json",
    "skill",
    "vendor",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let optimized = std::env::var("PROFILE").is_ok_and(|profile| profile == "release");
    let commit = optimized.then(commit).flatten();
    let suffix = commit
        .map(|commit| format!("+{commit}"))
        .unwrap_or_default();
    println!("cargo:rustc-env=BOBBY_BUILD_VERSION={version}{suffix}");
}

fn commit() -> Option<String> {
    // A source archive unpacked inside another repository must not report that
    // repository's commit.
    if git(&["rev-parse", "--show-prefix"])? != "crates/workflow-journal/" {
        return None;
    }
    let commit = git(&["rev-parse", "--short=12", "HEAD"])?;
    let mut status = vec!["status", "--porcelain", "--"];
    let sources = SOURCES.map(|source| format!("../../{source}"));
    status.extend(sources.iter().map(String::as_str));
    let dirty = !git(&status)?.is_empty();

    // The HEAD log changes on every commit, checkout and reset. Where git keeps
    // none, the missing path makes cargo run this script on every build.
    println!(
        "cargo:rerun-if-changed={}",
        git(&["rev-parse", "--git-path", "logs/HEAD"])?
    );
    for source in &sources {
        println!("cargo:rerun-if-changed={source}");
    }
    Some(if dirty {
        format!("{commit}-dirty")
    } else {
        commit
    })
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}
