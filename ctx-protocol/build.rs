//! Stamps the commit ctx is built from into [`ctx_protocol::VERSION`], so every installed piece can
//! say which build it is (`ctx status`, `ctx --version`).

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let o = Command::new("git").args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=CTX_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
    let commit = std::env::var("CTX_COMMIT").ok().filter(|c| !c.is_empty()).or_else(|| {
        // Commits and checkouts change these; editing files doesn't, so it rebuilds nothing.
        for f in ["HEAD", "logs/HEAD"] {
            if let Some(p) = git(&["rev-parse", "--git-path", f]).filter(|p| std::path::Path::new(p).exists()) {
                println!("cargo:rerun-if-changed={p}");
            }
        }
        git(&["rev-parse", "--short=12", "HEAD"])
    });
    println!("cargo:rustc-env=CTX_COMMIT={}", commit.unwrap_or_else(|| "unknown".into()));
}
