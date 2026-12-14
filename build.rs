use std::{path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    println!(
        "cargo:rustc-env=BUILD_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    let files = ["src", "build.rs", "Cargo.toml", "Cargo.lock"];
    for file in files {
        println!("cargo:rerun-if-changed={file}");
    }
    let mut revision = "unversioned".to_owned();
    // An unpacked source archive must not claim the enclosing project's revision.
    if Path::new(".git").exists() {
        for name in [
            Some("HEAD".into()),
            Some("packed-refs".into()),
            git(&["symbolic-ref", "-q", "HEAD"]),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
                let path = Path::new(&path);
                if path.exists() {
                    println!("cargo:rerun-if-changed={}", path.display());
                } else if name.starts_with("refs/")
                    && let Some(dir) = path.ancestors().find(|p| p.is_dir())
                {
                    println!("cargo:rerun-if-changed={}", dir.display());
                }
            }
        }
        if let Some(head) = git(&["rev-parse", "--verify", "HEAD"]) {
            let mut status = vec!["status", "--porcelain", "--untracked-files=all", "--"];
            status.extend(files);
            revision = if git(&status).as_deref() == Some("") {
                head
            } else {
                format!("{head}-dirty")
            };
        }
    }
    println!("cargo:rustc-env=SMART_BUILD_REVISION={revision}");
}
