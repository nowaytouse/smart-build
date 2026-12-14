use std::{fs, path::Path, process::Command};

fn cli(root: &Path, args: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(args)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("SYNTHETIC_VERSION")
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
    assert!(
        cli(root, &["--check"], false)
            .replace('\\', "/")
            .contains("src/main.rs")
    );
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
    fs::write(root.join("Resources/data"), "updated").unwrap();
    let log = cli(root, &[], true);
    assert!(
        log.contains("cached: Swift host")
            && log.contains("cached: Swift <swift-helper:Demo Writer>"),
        "{log}"
    );
    assert_eq!(
        fs::read_to_string(contents.join("Resources/data")).unwrap(),
        "updated"
    );
    fs::write(
        root.join("Writer.swift"),
        "@main struct Writer { static func main() { print(1) } }",
    )
    .unwrap();
    let log = cli(root, &[], true);
    assert!(
        log.contains("cached: Swift host")
            && log.contains("Compiling Swift:")
            && !log.contains("cached: Swift <swift-helper"),
        "{log}"
    );
    let recipe = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        recipe.replace(
            "frameworks = [\"Foundation\"]",
            "frameworks = [\"Foundation\", \"AppKit\"]",
        ),
    )
    .unwrap();
    let log = cli(root, &[], true);
    assert!(
        !log.contains("cached: Swift host") && log.contains("cached: Swift <swift-helper"),
        "{log}"
    );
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

#[test]
fn cargo_features_and_target_have_a_separate_verified_receipt() {
    let tmp = project();
    let root = tmp.path();
    fs::write(root.join("Cargo.toml"),
        "[package]\nname='worker'\nversion='0.1.0'\nedition='2021'\n[features]\ndefault=['other']\nother=[]\ndesktop=[]\n").unwrap();
    fs::write(root.join("src/main.rs"),
        "#[cfg(any(feature=\"other\",not(feature=\"desktop\")))] compile_error!(\"wrong features\"); fn main(){}").unwrap();
    fs::write(
        root.join("SmartBuild.toml"),
        "env_inputs=['SYNTHETIC_VERSION']\nfeatures=['desktop']\nno_default_features=true\noffline=true\njobs=1\ntarget_dir='target'",
    )
    .unwrap();
    let version = Command::new("rustc").arg("-vV").output().unwrap();
    let text = String::from_utf8(version.stdout).unwrap();
    let host = text.lines().find_map(|s| s.strip_prefix("host: ")).unwrap();
    cli(root, &["--target", "../invalid"], false);
    cli(root, &["--debug"], true);
    cli(root, &["--debug", "--check"], true);
    let changed = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(["--debug", "--check"])
        .env("SYNTHETIC_VERSION", "DIFFERENT_TEST_VALUE")
        .output()
        .unwrap();
    assert!(!changed.status.success());
    let receipt = fs::read_to_string(root.join(".smart-build/dev-default.json")).unwrap();
    assert!(receipt.contains("env:SYNTHETIC_VERSION"));
    assert!(
        root.join("target/debug")
            .join(format!("worker{}", std::env::consts::EXE_SUFFIX))
            .is_file()
    );
    cli(root, &["--target", host], true);
    cli(root, &["--target", host, "--check"], true);
    cli(root, &["--check"], false);
    let bin = root
        .join("target")
        .join(host)
        .join("release")
        .join(format!("worker{}", std::env::consts::EXE_SUFFIX));
    assert!(bin.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o600)).unwrap();
        cli(root, &["--target", host, "--verify"], false);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn rust_host_workers_and_mapped_resources_share_the_publication_guard() {
    let tmp = project();
    let root = tmp.path();
    fs::create_dir(root.join("src/bin")).unwrap();
    fs::write(root.join("src/bin/engine.rs"), "fn main(){}").unwrap();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/label"), "sample").unwrap();
    let config = root.join("SmartBuild.toml");
    let recipe = "bins=['worker','engine']\n[app]\nname='Demo'\nexecutable='worker'\nidentifier='test.demo'\n[app.macos]\nworkers_in_resources=true\n[app.macos.worker_names]\nengine='aux'\n[app.macos.resource_map]\n'nested/assets'='assets'\n'custom/label'='assets/label'\n";
    fs::write(&config, recipe).unwrap();
    cli(root, &[], true);
    let contents = root.join("Demo.app/Contents");
    assert!(contents.join("MacOS/worker").is_file());
    assert!(contents.join("Resources/aux").is_file());
    for dest in ["nested/assets/label", "custom/label"] {
        assert_eq!(
            fs::read_to_string(contents.join("Resources").join(dest)).unwrap(),
            "sample"
        );
    }
    cli(root, &["--check"], true);
    fs::write(&config, recipe.replace("custom/label", "../escape")).unwrap();
    cli(root, &["--plan"], false);
    fs::write(&config, recipe.replace("custom/label", "aux")).unwrap();
    assert!(cli(root, &[], false).contains("duplicate"));
    fs::write(config, recipe).unwrap();
    cli(root, &["--check"], true);
}

#[cfg(target_os = "macos")]
#[test]
fn swift_product_checks_sources_and_required_resources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("Sources/Tiny")).unwrap();
    fs::write(root.join("Package.swift"), "// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(name: \"Tiny\", targets: [.executableTarget(name: \"Tiny\")])").unwrap();
    let source = root.join("Sources/Tiny/main.swift");
    fs::write(&source, "print(42)").unwrap();
    fs::write(
        root.join("SmartBuild.toml"),
        "jobs=1\n[swift_package]\nproduct='Tiny'",
    )
    .unwrap();
    cli(root, &[], true);
    cli(root, &["--check"], true);
    fs::write(source, "print(43)").unwrap();
    cli(root, &["--check"], false);
    fs::write(
        root.join("SmartBuild.toml"),
        "[swift_package]\nproduct='Tiny'\nresources=['missing.json']",
    )
    .unwrap();
    cli(root, &[], false);
}

#[test]
fn revision_pin_checked_before_any_work_including_nested_workspaces() {
    let tmp = project();
    let root = tmp.path();
    let nested = root.join("worker");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    let pin = root.join("SmartBuild.lock");
    for value in ["main", "0123456789abcdef0123456789abcdef01234567", ""] {
        fs::write(&pin, value).unwrap();
        for args in [&[][..], &["--check"], &["--verify"], &["--plan"]] {
            let log = cli(&nested, args, false);
            assert!(
                log.contains("SmartBuild.lock") || log.contains("revision mismatch"),
                "{log}"
            );
        }
        assert!(!nested.join(".smart-build").exists());
    }
    let revision = env!("SMART_BUILD_REVISION");
    assert!(cli(root, &["--version"], true).contains(revision));
    if revision.len() == 40 {
        fs::write(&pin, format!("{revision}\r\n")).unwrap();
        cli(root, &[], true);
        cli(root, &["--check"], true);
        fs::remove_file(pin).unwrap();
        assert!(cli(root, &[], false).contains("removed"));
    }
}

#[test]
fn verify_binary_rejects_foreign_format_and_cpu() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bin = env!("CARGO_BIN_EXE_smart-build");
    let host = env!("BUILD_TARGET");
    let cpu = if host.starts_with("aarch64") {
        "x86_64"
    } else {
        "aarch64"
    };
    let wrong_cpu = format!("{cpu}-{}", host.split_once('-').unwrap().1);
    let wrong_os = if host.contains("windows") {
        "x86_64-apple-darwin"
    } else {
        "x86_64-pc-windows-msvc"
    };
    for target in [host, &wrong_cpu, wrong_os] {
        cli(
            root,
            &["--verify-binary", bin, "--target", target],
            target == host,
        );
    }
    fs::write(root.join("bad.exe"), "MZ").unwrap();
    cli(
        root,
        &["--target", host, "--verify-binary", "bad.exe"],
        false,
    );
    assert!(!root.join(".smart-build").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn universal_images_require_real_matching_slices() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("main.c"), "int main(void) {return 0;}").unwrap();
    assert!(
        Command::new("xcrun")
            .args([
                "clang", "-arch", "x86_64", "-arch", "arm64", "main.c", "-o", "dual"
            ])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    for target in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
        cli(root, &["--verify-binary", "dual", "--target", target], true);
    }
    let mut bytes = fs::read(root.join("dual")).unwrap();
    let offset = u32::from_be_bytes(bytes[16..20].try_into().unwrap()) as usize;
    bytes[offset] ^= 0xff;
    fs::write(root.join("dual"), bytes).unwrap();
    cli(
        root,
        &["--verify-binary", "dual", "--target", "x86_64-apple-darwin"],
        false,
    );
}

#[cfg(target_os = "macos")]
#[test]
fn interrupted_swap_reconciles_only_proven_bundles() {
    let tmp = project();
    let root = tmp.path();
    let app = root.join("Demo.app");
    let state = root.join(".smart-build");
    let pending = state.join("pending-Demo.json");
    let stage = state.join("candidate-Test01/Demo.app");
    fs::write(
        root.join("SmartBuild.toml"),
        "bins=['worker']\n[app]\nname='Demo'\nidentifier='test.demo'",
    )
    .unwrap();
    cli(root, &[], true);
    let receipt = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(state.join("app-Demo.json")).unwrap()).unwrap()
    };
    let installed = || {
        receipt()["outputs"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.starts_with("Demo.app/"))
            .map(|(p, v)| (p.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>()
    };
    let before = receipt();
    let old = installed();
    fs::create_dir(stage.parent().unwrap()).unwrap();
    fs::rename(&app, &stage).unwrap();
    fs::write(root.join("src/main.rs"), "fn main(){println!(\"new\");}").unwrap();
    cli(root, &[], true);
    let new = installed();
    assert_ne!(old, new);
    let journal = serde_json::to_vec(
        &serde_json::json!({"candidate":"candidate-Test01","previous":old,"next":new}),
    )
    .unwrap();
    fs::write(&pending, &journal).unwrap();
    assert!(cli(root, &["--check"], false).contains("interrupted"));
    assert!(pending.exists());
    assert!(cli(root, &[], true).contains("Recovered committed"));
    assert!(stage.exists() && !pending.exists());

    fs::write(
        state.join("app-Demo.json"),
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    fs::write(&pending, &journal).unwrap();
    fs::write(stage.join("unexpected"), "preserve").unwrap();
    assert!(cli(root, &[], false).contains("conflicting files"));
    assert!(pending.exists() && app.exists() && stage.join("unexpected").exists());
    fs::remove_file(stage.join("unexpected")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main( {").unwrap();
    assert!(cli(root, &[], false).contains("Rolled back interrupted"));
    assert!(!pending.exists());
    cli(root, &["--verify"], true);
    fs::write(&pending, &journal).unwrap();
    assert!(cli(root, &[], false).contains("Previous installation is intact"));
    assert!(!pending.exists() && stage.exists());

    fs::remove_file(state.join("app-Demo.json")).unwrap();
    fs::write(
        &pending,
        serde_json::to_vec(
            &serde_json::json!({"candidate":"candidate-Test02","previous":null,"next":old}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::create_dir(state.join("candidate-Test02")).unwrap();
    assert!(cli(root, &[], false).contains("Rolled back interrupted"));
    assert!(!app.exists() && state.join("candidate-Test02/Demo.app").exists());
}
