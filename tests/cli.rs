use std::{fs, path::Path, process::Command};

fn cli(root: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(args)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CODESIGN_IDENTITY")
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

#[cfg(target_os = "macos")]
#[test]
fn native_workspace_stages_and_adopts_with_isolated_validation() {
    let tmp = project();
    let root = tmp.path();
    fs::write(root.join("src/lib.rs"), "pub fn example() {}").unwrap();
    fs::write(
        root.join("SmartBuild.toml"),
        include_str!("../examples/desktop.toml"),
    )
    .unwrap();
    fs::write(
        root.join("main.swift"),
        r#"import Foundation
if Bundle.main.bundleIdentifier != "org.example.demo.qa"
    || ProcessInfo.processInfo.environment["DEMO_STATE"] == nil
    || !FileManager.default.fileExists(atPath:Bundle.main.bundlePath + "/Contents/Resources/worker")
    || !CommandLine.arguments.contains("--self-test") { exit(7) }
"#,
    )
    .unwrap();
    fs::write(
        root.join("Writer.swift"),
        "@main struct Writer { static func main() {} }",
    )
    .unwrap();
    fs::create_dir(root.join("Resources")).unwrap();
    fs::write(root.join("Resources/data"), "payload").unwrap();
    fs::write(root.join("icon.icns"), "sample").unwrap();
    for language in ["en", "ja"] {
        let dir = root.join(format!("Resources/{language}.lproj"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("InfoPlist.strings"), r#""CFBundleName" = "Demo";"#).unwrap();
        fs::write(root.join(format!("{language}.json")), r#"{"ok":"OK"}"#).unwrap();
    }
    for (file, id, exe) in [
        ("Info.plist", "org.example.demo", "Demo"),
        ("Writer.plist", "org.example.writer", "writer"),
    ] {
        fs::write(
            root.join(file),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleName</key><string>{exe}</string>
<key>CFBundleExecutable</key><string>{exe}</string>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>1</string>
<key>CFBundleIconFile</key><string>icon</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
<key>Revision</key><string>initial</string>
</dict></plist>"#
            ),
        )
        .unwrap();
    }
    let log = cli(root, &["--stage"], true);
    let app = root.join("Demo.app");
    assert!(!app.exists() && !root.join(".smart-build/app-Demo.json").exists());
    let candidate = log
        .lines()
        .find_map(|line| line.strip_prefix("Verified candidate (not deployed): "))
        .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let stage = root.join(candidate);
    assert_eq!(
        stage
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    fs::rename(stage, &app).unwrap();
    let contents = app.join("Contents");
    for p in [
        "Helpers/Demo Writer.app/Contents/MacOS/writer",
        "Helpers/Demo Writer.app/Contents/Resources/icon.icns",
        "Frameworks/libworker.dylib",
        "Resources/libworker.dylib",
        "Resources/worker",
        "Resources/data",
        "Resources/ja.lproj/Localizable.strings",
    ] {
        assert!(contents.join(p).is_file(), "{p}");
    }
    let info =
        fs::read_to_string(contents.join("Helpers/Demo Writer.app/Contents/Info.plist")).unwrap();
    assert!(
        info.contains("org.example.writer")
            && info.contains("<string>Demo</string>")
            && info.contains("0.1.0")
    );
    let config = root.join("SmartBuild.toml");
    let template = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        template.replace("org.example.demo\"", "org.example.other\""),
    )
    .unwrap();
    assert!(cli(root, &["--adopt"], false).contains("unrelated"));
    fs::write(&config, template).unwrap();
    let log = cli(root, &["--adopt"], true);
    let retained = log
        .lines()
        .find_map(|line| line.strip_prefix("Previous app retained: "))
        .unwrap();
    assert!(root.join(retained).join("Contents/MacOS/Demo").is_file());
    cli(root, &["--check"], true);
    cli(root, &["--adopt"], false);
    let info = root.join("Resources/ja.lproj/InfoPlist.strings");
    let saved = fs::read(&info).unwrap();
    fs::remove_file(&info).unwrap();
    assert!(cli(root, &[], false).contains("InfoPlist.strings"));
    fs::write(info, saved).unwrap();
    fs::write(root.join("ja.json"), r#"{"missing":"OK"}"#).unwrap();
    assert!(cli(root, &[], false).contains("localization keys"));
    cli(root, &["--verify"], true);
    cli(root, &["--check"], false);
}

#[cfg(target_os = "macos")]
#[test]
fn invalid_signing_identity_and_racing_source_keep_prior_app() {
    let temp = project();
    let root = temp.path();
    let config = root.join("SmartBuild.toml");
    let recipe = "bins=['worker']\n[app]\nname='Immutable'\nidentifier='org.example.immutable'\nself_test=['test']";
    fs::write(&config, recipe).unwrap();
    cli(root, &[], true);
    let host = root.join("Immutable.app/Contents/MacOS/Immutable");
    let before = fs::read(&host).unwrap();
    fs::write(
        &config,
        format!(
            "{recipe}\n[app.macos]\nsigning_identity='Missing Synthetic Test Certificate 23fb0f57'"
        ),
    )
    .unwrap();
    assert!(cli(root, &[], false).contains("no implicit fallback"));
    assert_eq!(before, fs::read(&host).unwrap());
    fs::write(&config, recipe).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){std::fs::write("src/main.rs","fn main(){}").unwrap();}"#,
    )
    .unwrap();
    assert!(cli(root, &[], false).contains("inputs changed"));
    assert_eq!(before, fs::read(host).unwrap());
    cli(root, &["--verify"], true);
}
