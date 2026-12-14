use std::{fs, path::Path, process::Command};

fn cli(root: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(args)
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.success(), success, "{log}");
    log
}

fn project() -> tempfile::TempDir {
    let tmp = tempfile::Builder::new()
        .prefix("smart build ")
        .tempdir()
        .unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='worker'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main(){println!(\"one\");}").unwrap();
    assert!(
        Command::new("cargo")
            .current_dir(root)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap()
            .success()
    );
    tmp
}

#[test]
fn cargo_receipt_tracks_input_drift_and_output_tampering() {
    let tmp = project();
    let root = tmp.path();
    cli(root, &["--plan"], true);
    cli(root, &["--check"], false);
    assert!(!root.join(".smart-build").exists() && !root.join("target").exists());
    cli(root, &[], true);
    assert!(cli(root, &[], true).contains("cached: worker"));
    cli(root, &["--check"], true);
    fs::write(root.join("src/main.rs"), "fn main( {").unwrap();
    assert!(cli(root, &["--check"], false).contains("src/main.rs"));
    cli(root, &[], false);
    cli(root, &["--verify"], true);
    let bin = root
        .join("target/release")
        .join(format!("worker{}", std::env::consts::EXE_SUFFIX));
    fs::write(bin, "damaged").unwrap();
    assert!(cli(root, &["--verify"], false).contains("artifact changed"));
    fs::write(root.join("src/main.rs"), "fn main(){}").unwrap();
    cli(root, &[], true);
    fs::write(
        root.join("target/release")
            .join(format!("worker{}", std::env::consts::EXE_SUFFIX)),
        "different",
    )
    .unwrap();
    assert!(cli(root, &[], false).contains("changed artifact"));
}

#[test]
fn recipe_rejects_invalid_paths_and_unknown_options() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("SmartBuild.toml");
    for text in [
        "inputs=['../private']",
        "biins=['typo']",
        "bins=['worker']\n[app]\nname='../name'\nidentifier='test.id'",
    ] {
        fs::write(&path, text).unwrap();
        cli(tmp.path(), &["--plan"], false);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn mixed_app_rejects_failed_self_test_and_unmanaged_changes() {
    let tmp = project();
    let root = tmp.path();
    let app = root.join("Demo.app");
    let host = app.join("Contents/MacOS/Demo");
    let swift = root.join("main.swift");
    fs::write(root.join("SmartBuild.toml"),"bins=['worker']\n[app]\nname='Demo'\nidentifier='test.example.demo'\nswift=['main.swift']\nself_test=['--self-test']").unwrap();
    fs::write(&swift, "print(\"first\")").unwrap();
    fs::create_dir(&app).unwrap();
    assert!(cli(root, &[], false).contains("without a receipt"));
    fs::remove_dir(&app).unwrap();
    cli(root, &[], true);
    cli(root, &["--check"], true);
    assert!(app.join("Contents/MacOS/worker").exists());
    assert!(cli(root, &[], true).contains("App unchanged"));
    fs::write(root.join("src/main.rs"), "fn main(){println!(\"123\");}").unwrap();
    assert!(cli(root, &[], true).contains("cached: Swift host"));
    let old = fs::read(&host).unwrap();
    fs::write(&swift, "import Darwin\nexit(13)").unwrap();
    assert!(cli(root, &[], false).contains("13"));
    assert_eq!(fs::read(&host).unwrap(), old);
    fs::write(&swift, "print(\"second\")").unwrap();
    cli(root, &[], true);
    assert_ne!(fs::read(&host).unwrap(), old);
    cli(root, &["--verify"], true);
    fs::write(app.join("extra"), "unmanaged").unwrap();
    assert!(cli(root, &["--force"], false).contains("unmanaged"));
    assert!(app.join("extra").exists());
    cli(root, &["--verify"], false);
}

#[cfg(target_os = "macos")]
#[test]
fn running_rust_app_defers_refresh_and_keeps_its_receipt() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("SmartBuild.toml"),
        "bins=['worker']\n[app]\nname='Running'\nidentifier='test.example.running'",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){
        std::fs::write("ready","").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(20));
    }"#,
    )
    .unwrap();
    cli(root, &[], true);
    let host = root.join("Running.app/Contents/MacOS/Running");
    let prior = fs::read(&host).unwrap();
    let receipt = root.join(".smart-build/app-Running.json");
    let prior_receipt = fs::read(&receipt).unwrap();
    let mut child = Command::new(&host).current_dir(root).spawn().unwrap();
    for _ in 0..100 {
        if root.join("ready").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(root.join("ready").is_file());
    fs::write(root.join("src/main.rs"), "fn main(){}").unwrap();
    let out = cli(root, &[], false);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(out.contains("deployment deferred"), "{out}");
    assert_eq!(fs::read(&host).unwrap(), prior);
    assert_eq!(fs::read(&receipt).unwrap(), prior_receipt);
    assert!(cli(root, &[], true).contains("Deployed"));
    assert_ne!(fs::read(&host).unwrap(), prior);
}

#[cfg(target_os = "macos")]
#[test]
fn external_is_opt_in_and_audits_the_delivered_image() {
    let tmp = project();
    let root = tmp.path();
    let recipe = root.join("SmartBuild.toml");
    fs::write(
        &recipe,
        "bins=['worker']\n[app]\nname='Adapter'\nidentifier='test.example.adapter'",
    )
    .unwrap();
    cli(root, &[], true);
    let external = r#"inputs=["src"]
[external]
command=["/usr/bin/touch","marker"]
bundle="Adapter.app"
[external.images]
"Contents/MacOS/Adapter"="target/release/worker"
"#;
    fs::write(&recipe, external).unwrap();
    cli(root, &["--plan"], true);
    cli(root, &["--verify"], true);
    cli(root, &[], false);
    assert!(!root.join("marker").exists());
    cli(root, &["--config", "SmartBuild.toml"], true);
    assert!(root.join("marker").exists());
    cli(root, &["--check"], true);
    fs::write(root.join("target/release/worker"), "wrong image").unwrap();
    cli(root, &["--verify"], false);
}
