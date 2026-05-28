use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-ObjC");
    }

    println!("cargo:rerun-if-env-changed=CODEX_BUILD_VERSION");

    let version = env::var("CODEX_BUILD_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(compute_git_version)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    println!("cargo:rustc-env=CODEX_BUILD_VERSION={version}");
}

fn compute_git_version() -> Option<String> {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").ok()?;
    let repo_root = Path::new(&manifest_dir).parent()?;

    let output = Command::new("git")
        .arg("describe")
        .arg("--tags")
        .arg("--match")
        .arg("rust-v[0-9]*")
        .arg("--always")
        .arg("--dirty")
        .current_dir(repo_root)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let raw = String::from_utf8(output.stdout).ok()?;
    let described = raw.trim();
    if described.is_empty() {
        return None;
    }

    let stripped = described.strip_prefix("rust-v").unwrap_or(described);
    Some(stripped.to_string())
}
