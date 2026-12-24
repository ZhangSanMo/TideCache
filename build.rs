use std::process::{Command, Stdio};

fn git_output(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    println!("cargo:rerun-if-env-changed=TIDECACHE_BUILD_REV");

    let rev = std::env::var("TIDECACHE_BUILD_REV")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let Some(sha) = git_output(&["rev-parse", "--short", "HEAD"]).filter(|s| !s.is_empty())
            else {
                return "unknown".to_string();
            };
            let dirty = git_output(&["status", "--porcelain"])
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if dirty {
                format!("{}-dirty", sha)
            } else {
                sha
            }
        });

    println!("cargo:rustc-env=TIDECACHE_BUILD_REV={}", rev);
}
