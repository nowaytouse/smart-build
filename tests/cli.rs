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

fn report(root: &Path, args: &[&str], success: bool) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(args)
        .arg("--json")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CODESIGN_IDENTITY")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON object");
    assert_eq!(json["schema"], 1);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("smart build "));
    json
}

#[test]
fn versions_identifies_the_first_cli_without_executing_it_or_loading_a_project() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = format!("smart-build{}", std::env::consts::EXE_SUFFIX);
    let other = bin.join(&exe);
    fs::write(&other, "#!/bin/sh\nprintf executed > ran\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(tmp.path().join("SmartBuild.lock"), "broken").unwrap();
    fs::write(
        tmp.path().join(".crates.toml"),
        format!("[v1]\n'smart-build 0.2.1 (registry)' = ['{exe}']"),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(tmp.path())
        .arg("--versions")
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("First absolute PATH match") && text.contains("Cargo record: 0.2.1"),
        "{text}"
    );
    assert!(!tmp.path().join("ran").exists());
}

#[test]
fn a_stale_install_is_reported_even_when_the_version_number_matches() {
    let tmp = project();
    let root = tmp.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let name = format!("smart-build{}", std::env::consts::EXE_SUFFIX);
    let exe = bin.join(&name);
    fs::copy(env!("CARGO_BIN_EXE_smart-build"), &exe).unwrap();
    let revision = "a".repeat(40);
    let version = env!("CARGO_PKG_VERSION");
    fs::write(
        root.join(".crates.toml"),
        format!("[v1]\n'smart-build {version} (git+https://private_canary/repo#{revision})' = ['{name}']"),
    ).unwrap();
    let out = Command::new(&exe)
        .current_dir(root)
        .arg("--versions")
        .output()
        .unwrap();
    assert!(out.status.success());
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(
        warning.contains(&revision) && warning.contains("--target-dir"),
        "{warning}"
    );
    assert!(!warning.contains("private_canary"));
    for allowed in [true, false] {
        if !allowed {
            fs::write(root.join("SmartBuild.lock"), "invalid").unwrap();
        }
        let status = Command::new(&exe)
            .current_dir(root)
            .args(["--status", "--json"])
            .output()
            .unwrap();
        assert_eq!(status.status.success(), allowed);
        let details: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(details["conflicting_install_record"]["revision"], revision);
        assert!(!details.to_string().contains("private_canary"));
    }
}

#[cfg(unix)]
#[test]
fn path_alias_does_not_report_a_second_builder() {
    let tmp = project();
    let bin = tmp.path().join("alias");
    let exe = Path::new(env!("CARGO_BIN_EXE_smart-build"));
    std::os::unix::fs::symlink(exe.parent().unwrap(), &bin).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let invoke = |args: &[&str]| {
        let out = Command::new(bin.join("smart-build"))
            .current_dir(tmp.path())
            .args(args)
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let json: serde_json::Value = serde_json::from_str(&invoke(&["--status", "--json"])).unwrap();
    assert_eq!(json["builder_source"], "PATH");
    assert!(!invoke(&["--status"]).contains("PATH selects another"));
    let versions = invoke(&["--versions"]);
    assert!(
        !versions
            .lines()
            .any(|l| l.starts_with("PATH: ") && l.contains(exe.to_str().unwrap()))
    );
}

#[test]
fn automatic_inputs_follow_the_cargo_workspace_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pkg = root.join("tools/utility");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver='2'\nmembers=['tools/*']",
    )
    .unwrap();
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname='utility'\nversion='0.1.0'\nedition='2021'",
    )
    .unwrap();
    fs::write(pkg.join("src/main.rs"), "mod ui; fn main(){ui::start()}").unwrap();
    fs::write(pkg.join("src/ui.rs"), "pub fn start(){}").unwrap();
    assert!(
        Command::new("cargo")
            .current_dir(root)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap()
            .success()
    );
    cli(root, &["--plan"], true);
    assert!(!root.join("target").exists() && !root.join(".smart-build").exists());
    cli(root, &[], true);
    fs::write(pkg.join("README.md"), "documentation").unwrap();
    cli(root, &["--check"], true);
    fs::write(
        pkg.join("src/ui.rs"),
        "pub fn start(){ println!(\"changed\"); }",
    )
    .unwrap();
    assert_eq!(
        report(root, &["--check"], false)["input_changes"]["rust"],
        1
    );
}

#[test]
fn closed_report_pipe_is_quiet_and_preserves_check_failure() {
    let tmp = project();
    for (args, code) in [
        (&["--plan"][..], 0),
        (&["--status", "--json"], 0),
        (&["--feedback"], 0),
        (&["--versions"], 0),
        (&["--check", "--json"], 1),
    ] {
        // Close the consumer first so even a short report deterministically hits EPIPE.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(tmp.path())
            .args(args)
            .env_remove("CARGO_TARGET_DIR")
            .env("CARGO_NET_OFFLINE", "true")
            .stdout(writer)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
    }
    assert!(!tmp.path().join(".smart-build").exists());
}

#[test]
fn closed_progress_pipes_do_not_interrupt_builds_or_mask_errors() {
    let tmp = project();
    let root = tmp.path();
    let closed = || {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        writer
    };
    for (file, code, outcome) in [("good.jsonl", 0, "verified"), ("bad.jsonl", 1, "failed")] {
        if code != 0 {
            fs::write(root.join("src/main.rs"), "fn main( {").unwrap();
        }
        let status = Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(root)
            .args(["--events", file])
            .env_remove("CARGO_TARGET_DIR")
            .env("CARGO_NET_OFFLINE", "true")
            .stdout(closed())
            .stderr(closed())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code));
        let lines = fs::read_to_string(root.join(file)).unwrap();
        let last: serde_json::Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(last["event"], "finish");
        assert_eq!(last["detail"], outcome);
        assert_eq!(
            report(root, &["--status"], true)["last_attempt"]["outcome"],
            outcome
        );
        cli(root, &["--verify"], true);
    }
}

#[test]
fn read_only_reports_keep_attempts_separate_and_respect_writer_lock() {
    let tmp = project();
    let root = tmp.path();
    let state = root.join(".smart-build");
    assert_eq!(report(root, &["--status"], true)["status"], "no_receipt");
    let plan = report(root, &["--plan"], true);
    assert_eq!(plan["plan"]["cargo_bins"], true);
    assert_eq!(plan["plan"]["managed_app"], false);
    assert!(!state.exists());
    cli(root, &[], true);
    let first = report(root, &["--check"], true);
    assert_eq!(first["status"], "verified");
    assert!(first["next_step"].is_null());
    assert_eq!(first["last_attempt"]["built"], 1);
    assert!(first["last_attempt"]["phase_ms"]["cargo"].is_number());
    cli(root, &[], true);
    assert_eq!(
        report(root, &["--status"], true)["last_attempt"]["reused"],
        1
    );

    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(state.join("build.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    for flag in ["--status", "--plan", "--check"] {
        assert_eq!(report(root, &[flag], false)["status"], "build_active");
    }
    cli(root, &[], false);
    drop(lock);

    fs::write(root.join("src/main.rs"), "fn main( {").unwrap();
    cli(root, &[], false);
    let failed = report(root, &["--check"], false);
    assert_eq!(failed["status"], "inputs_changed");
    assert!(
        failed["next_step"]
            .as_str()
            .unwrap()
            .contains("smart-build")
    );
    let text = cli(root, &["--status"], true);
    assert!(text.starts_with("Inputs changed"), "{text}");
    assert!(text.contains("cargo_build") && text.contains("--status --json"));
    assert!(!text.contains("Median ") && !text.contains("successful builds by type"));
    assert_eq!(failed["last_attempt"]["outcome"], "failed");
    assert_eq!(failed["last_attempt"]["phase"], "cargo");
    assert_eq!(failed["last_attempt"]["reason"], "cargo_build");
    assert_eq!(failed["last_attempt"]["cargo_finished"], false);
    assert!(failed["last_attempt"]["child"]["code"].is_number());
    assert_eq!(failed["recent_builds"].as_array().unwrap().len(), 2);
    assert_eq!(failed["recent_builds"][0]["reused"], 1);
    assert_eq!(failed["history"]["sample_count"], 2);
    assert!(failed["history"]["median_phase_ms"]["cargo"].is_number());
    assert_eq!(failed["history"]["latest_kind"], "cached");
    assert_eq!(failed["history"]["groups"]["full"]["sample_count"], 1);
    assert!(failed["history"]["latest_delta_ms"].is_null());
    assert_eq!(failed["input_changes"]["rust"], 1);
    assert_eq!(failed["artifacts_verified"], true);
    cli(root, &["--verify"], true);
}

#[cfg(target_os = "macos")]
#[test]
fn failed_signing_reuses_only_intact_swift_and_never_claims_deployment() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let config = root.join("SmartBuild.toml");
    let recipe = "[app]\nname='Sample'\nidentifier='test.example.Sample'\nswift=['main.swift']\nself_test=['test']\n";
    let bad = format!("{recipe}[app.macos]\nsigning_identity='Missing Synthetic Certificate 4489'");
    fs::write(root.join("main.swift"), "print(1)").unwrap();
    fs::write(&config, &bad).unwrap();
    cli(root, &[], false);
    let status = report(root, &["--status"], true);
    assert_eq!(status["status"], "no_receipt");
    assert_eq!(status["last_attempt"]["phase"], "signing");
    assert!(!root.join("Sample.app").exists());
    let image = || {
        fs::read_dir(root.join(".smart-build"))
            .unwrap()
            .map(|item| item.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("swift-")
                    && p.extension().is_none()
            })
    };
    fs::write(image().unwrap(), b"corrupt").unwrap();
    assert!(cli(root, &[], false).contains("Compiling Swift:"));
    fs::write(&config, recipe).unwrap();
    let retry = cli(root, &[], true);
    assert!(
        retry.contains("resumed: Swift host") && !retry.contains("Compiling Swift:"),
        "{retry}"
    );
    assert!(image().is_none());
    let good = report(root, &["--check"], true);
    assert_eq!(good["bundle_verified"], true);
    assert_eq!(good["last_attempt"]["self_test_passed"], true);
    assert_eq!(good["last_attempt"]["outcome"], "deployed");

    let copy = root.join("Other Copy.app");
    fs::rename(root.join("Sample.app"), &copy).unwrap();
    let selected = ["--check", "--installed", "Other Copy.app"];
    assert_eq!(report(root, &selected, true)["status"], "verified");
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "delivery_mismatch"
    );
    fs::write(root.join("main.swift"), "print(2)").unwrap();
    cli(root, &["--stage"], true);
    let staged = report(root, &selected, false);
    assert_eq!(staged["status"], "inputs_changed");
    assert_eq!(staged["last_attempt"]["outcome"], "staged");
    assert_eq!(staged["bundle_verified"], true);
    cli(root, &[], true);
    assert_eq!(
        report(root, &selected, false)["status"],
        "delivery_mismatch"
    );
    assert_eq!(report(root, &["--check"], true)["status"], "verified");
    assert!(copy.is_dir());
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
fn only_a_verified_feature_variant_can_return_from_cache() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='worker'\nversion='0.1.0'\nedition='2021'\n[features]\na=[]\nb=[]\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){
            #[cfg(feature="a")] println!("{}", include_str!("../a.txt"));
            #[cfg(feature="b")] println!("{}", include_str!("../b.txt"));
        }"#,
    )
    .unwrap();
    fs::write(root.join("a.txt"), "a").unwrap();
    fs::write(root.join("b.txt"), "b").unwrap();
    for feature in ["a", "b", "a"] {
        fs::write(
            root.join("SmartBuild.toml"),
            format!("features=['{feature}']\n"),
        )
        .unwrap();
        cli(root, &["--debug"], true);
        cli(root, &["--debug", "--check"], true);
        let bin = root.join(format!(
            "target/debug/worker{}",
            std::env::consts::EXE_SUFFIX
        ));
        let output = Command::new(bin).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), feature);
    }
    // Do not keep the prior variant's retired input in the new receipt.
    fs::write(root.join("b.txt"), "unrelated").unwrap();
    cli(root, &["--debug", "--check"], true);
    let triple = env!("BUILD_TARGET")
        .to_ascii_uppercase()
        .replace(['-', '.'], "_");
    for (key, value, valid) in [
        ("CARGO_PROFILE_DEV_OPT_LEVEL".to_owned(), "1", false),
        (
            format!("CARGO_TARGET_{triple}_LINKER"),
            "private_marker",
            false,
        ),
        (
            format!("CARGO_TARGET_{triple}_RUSTFLAGS"),
            "--cfg=private_marker",
            false,
        ),
        ("CARGO_PROFILE_RELEASE_OPT_LEVEL".into(), "1", true),
        ("CARGO_BUILD_JOBS".into(), "1", true),
        (
            "CARGO_TARGET_ANOTHER_PLATFORM_LINKER".into(),
            "private_marker",
            true,
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(root)
            .args(["--debug", "--check", "--json"])
            .env_remove("CARGO_TARGET_DIR")
            .env("CARGO_NET_OFFLINE", "true")
            .env(&key, value)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), valid, "{key}: {output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private_marker"));
    }
}

#[cfg(unix)]
#[test]
fn cargo_reports_must_still_belong_to_the_project_after_cargo_exits() {
    use std::os::unix::fs::PermissionsExt;
    // Reproduce the exact hand-off with no timing assumptions. The launcher
    // withholds Cargo's JSON until a second workspace has tried to publish.
    let dir = tempfile::Builder::new()
        .prefix("shared output ")
        .tempdir()
        .unwrap();
    let root = dir.path();
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    let config = root.join(".cargo/config.toml");
    fs::write(&config, "[build]\ntarget-dir='shared'\n").unwrap();
    for name in ["first", "second"] {
        let project = root.join(name);
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join("Cargo.toml"),format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[features]\nother=[]\n[[bin]]\nname='worker'\npath='src/main.rs'\n")).unwrap();
        fs::write(
            project.join("src/main.rs"),
            format!("fn main(){{println!(\"{{}}\",if cfg!(feature=\"other\"){{\"other\"}}else{{\"{name}\"}});}}"),
        )
        .unwrap();
        assert!(
            Command::new("cargo")
                .current_dir(&project)
                .args(["generate-lockfile", "--offline"])
                .status()
                .unwrap()
                .success()
        );
    }
    let launcher = tools.join("cargo");
    fs::write(
        &launcher,
        r#"#!/bin/sh
set -eu
export PATH="$REAL_PATH"
if [ "$1" != build ]; then exec cargo "$@"; fi
cargo "$@" > ../messages
case "$RIVAL $* " in
    "no-finish "*" --frozen "*) grep -v '"reason":"build-finished"' ../messages; exit 0;;
    "no-product "*" --frozen "*) grep -v '"reason":"compiler-artifact"' ../messages; exit 0;;
    "no-finish "*|"no-product "*) cat ../messages; exit 0;;
esac
cd ../second
if [ "$RIVAL" = external ]; then
    cargo build --frozen --config 'build.dep-info-basedir="."'
elif [ "$RIVAL" = ordinary ]; then
    cargo build --frozen
elif [ "$RIVAL" = samebase ]; then
    cd ../first
    cargo build --frozen --features other --config "build.dep-info-basedir=\"$(cd ../shared && pwd)\""
elif [ "$RIVAL" = feature ]; then
    cd ../first
    cargo build --frozen --features other
elif "$BUILDER" --debug > ../rival-output 2> ../diagnostic; then
    test "$RIVAL" = separate
else
    test "$RIVAL" = shared
    grep -q cargo_target ../diagnostic
fi
cat ../messages
"#,
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let mock_path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&path))).unwrap();
    let first = root.join("first");
    let builder = env!("CARGO_BIN_EXE_smart-build");
    let build = |mode: &str| {
        Command::new(builder)
            .current_dir(&first)
            .arg("--debug")
            .env("BUILDER", builder)
            .env("RIVAL", mode)
            .env("PATH", &mock_path)
            .env("REAL_PATH", &path)
            .env_remove("CARGO_TARGET_DIR")
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap()
    };
    let product = |path: &str, expected: &str| {
        let result = Command::new(root.join(path)).output().unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), expected);
    };
    for rival in ["samebase", "external", "ordinary", "feature"] {
        let rejected = build(rival);
        assert!(
            !rejected.status.success()
                && String::from_utf8_lossy(&rejected.stderr).contains("cargo_reuse"),
            "{rejected:?}"
        );
        assert!(!first.join(".smart-build/dev-default.json").exists());
        product(
            "shared/debug/worker",
            if matches!(rival, "feature" | "samebase") {
                "other"
            } else {
                "second"
            },
        );
    }
    for (mode, reason) in [
        ("no-finish", "cargo_incomplete"),
        ("no-product", "cargo_reuse"),
    ] {
        let rejected = build(mode);
        assert!(
            !rejected.status.success()
                && String::from_utf8_lossy(&rejected.stderr).contains(reason),
            "{rejected:?}"
        );
        assert!(!first.join(".smart-build/dev-default.json").exists());
    }
    let guarded = build("shared");
    assert!(guarded.status.success(), "{guarded:?}");
    product("shared/debug/worker", "first");
    cli(&first, &["--debug", "--check"], true);
    fs::write(&config, "[build]\ntarget-dir='other'\n").unwrap();
    cli(&first, &["--debug", "--check"], false);
    fs::create_dir(root.join("second/.cargo")).unwrap();
    fs::write(
        root.join("second/.cargo/config.toml"),
        "[build]\ntarget-dir='own'\n",
    )
    .unwrap();
    let distinct = build("separate");
    assert!(distinct.status.success(), "{distinct:?}");
    product("other/debug/worker", "first");
    product("second/own/debug/worker", "second");
}

#[test]
fn an_explicit_final_directory_does_not_override_the_intermediate_directory() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("SmartBuild.toml"),
        "inputs=['src']\ntarget_dir='target'\n",
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
        println!("cargo::rerun-if-changed=src/main.rs");
        println!("cargo::rustc-env=FIXTURE_CACHE={}", std::env::var("OUT_DIR").unwrap());
    }"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { println!("{}", env!("FIXTURE_CACHE")); }"#,
    )
    .unwrap();
    let check = |name: &str, args: &[&str], expected| {
        let output = Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(root)
            .arg("--debug")
            .args(args)
            .env_remove("CARGO_TARGET_DIR")
            .env("CARGO_BUILD_BUILD_DIR", root.join(name))
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        assert_eq!(output.status.success(), expected, "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(name));
    };
    for (here, other) in [("cache-a", "cache-b"), ("cache-b", "cache-a")] {
        check(here, &[], true);
        let exe = root.join(format!(
            "target/debug/worker{}",
            std::env::consts::EXE_SUFFIX
        ));
        let result = Command::new(exe).output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains(here));
        check(here, &["--check", "--json"], true);
        check(other, &["--check", "--json"], false);
    }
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
    let error = report(root, &["--check"], false);
    assert_eq!(error["artifact_issue"]["reason"], "changed");
    assert_eq!(
        error["artifact_issue"]["component"],
        format!("worker{}", std::env::consts::EXE_SUFFIX)
    );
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
fn incomplete_build_evidence_cannot_verify_a_subset_of_the_products() {
    let tmp = project();
    let root = tmp.path();
    fs::create_dir(root.join("src/bin")).unwrap();
    fs::write(root.join("src/bin/other.rs"), "fn main(){}").unwrap();
    fs::write(root.join("SmartBuild.toml"), "bins=['worker','other']").unwrap();
    cli(root, &[], true);
    let path = root.join(".smart-build/receipt.json");
    let original = fs::read(&path).unwrap();
    let mut saved: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let other = format!("other{}", std::env::consts::EXE_SUFFIX);
    let matches = |s: &str| Path::new(s).ends_with(&other);
    saved["outputs"]
        .as_object_mut()
        .unwrap()
        .retain(|p, _| !matches(p));
    saved["executables"]
        .as_array_mut()
        .unwrap()
        .retain(|p| !matches(p.as_str().unwrap()));
    fs::remove_file(root.join("target/release").join(&other)).unwrap();
    fs::write(&path, saved.to_string()).unwrap();
    assert_eq!(report(root, &["--check"], false)["reason"], "receipt");
    cli(root, &["--verify"], false);
    fs::write(&path, &original).unwrap();
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "artifact_mismatch"
    );
    cli(root, &[], true);
    cli(root, &["--check"], true);
}

#[test]
fn damaged_diagnostics_do_not_hide_other_targets_or_invalidate_a_good_receipt() {
    let tmp = project();
    let root = tmp.path();
    cli(root, &[], true);
    let state = root.join(".smart-build");
    fs::rename(
        state.join("receipt.last.json"),
        state.join("dev-default.last.json"),
    )
    .unwrap();
    fs::write(state.join("receipt.last.json"), "private_canary").unwrap();
    let status = report(root, &["--check"], true);
    assert_eq!(status["status"], "verified");
    assert!(status["last_attempt"].is_null());
    assert_eq!(status["history_issue"], "unreadable");
    let text = cli(root, &["--feedback"], false);
    assert!(!text.contains("private_canary"));
    let rows: serde_json::Value = serde_json::from_str(&text).unwrap();
    let row = &rows["projects"][0];
    assert_eq!(row["status"], "partial");
    assert_eq!(row["targets"].as_array().unwrap().len(), 1);
    assert_eq!(row["unreadable_targets"], 1);
    cli(root, &[], true);
    cli(root, &["--feedback"], true);
}

#[cfg(unix)]
#[test]
fn state_readers_do_not_follow_receipt_or_log_symlinks() {
    let tmp = project();
    let root = tmp.path();
    cli(root, &[], true);
    for name in ["receipt.last.json", "receipt.json"] {
        let file = root.join(".smart-build").join(name);
        let saved = file.with_extension("backup");
        fs::rename(&file, &saved).unwrap();
        std::os::unix::fs::symlink(saved, file).unwrap();
        if name == "receipt.last.json" {
            let status = report(root, &["--check"], true);
            assert_eq!(status["history_issue"], "unreadable");
            assert!(status["last_attempt"].is_null());
        }
    }
    assert_eq!(report(root, &["--check"], false)["reason"], "receipt");
    cli(root, &["--verify"], false);
    cli(root, &["--feedback"], false);
}

#[test]
fn changing_one_bin_keeps_the_other_bin_reusable() {
    let tmp = project();
    let root = tmp.path();
    fs::create_dir(root.join("src/bin")).unwrap();
    let helper = root.join("src/bin/helper.rs");
    fs::write(&helper, "fn main() {}").unwrap();
    cli(root, &[], true);
    fs::write(&helper, "fn main(){println!(\"changed\");}").unwrap();
    let plan = report(root, &["--plan"], true);
    let helper = format!("helper{}", std::env::consts::EXE_SUFFIX);
    assert_eq!(
        plan["changed_dependencies_by_product"],
        serde_json::json!({(helper.as_str()):1})
    );
    cli(root, &[], true);
    let status = report(root, &["--check"], true);
    assert_eq!(status["last_attempt"]["input_changes"]["rust"], 1);
    assert_eq!(status["last_attempt"]["built"], 1);
    assert_eq!(status["last_attempt"]["reused"], 1);
    let worker = format!("worker{}", std::env::consts::EXE_SUFFIX);
    assert_eq!(status["last_attempt"]["cargo_products"][&helper], "built");
    assert_eq!(status["last_attempt"]["cargo_products"][&worker], "reused");
    assert_eq!(
        status["last_attempt"]["cargo_rebuild_dependency_changes"],
        plan["changed_dependencies_by_product"]
    );
}

#[test]
fn cargo_rebuild_with_no_recorded_dependency_change_is_visible() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { println!("{:?}", option_env!("SYNTHETIC_VERSION")); }"#,
    )
    .unwrap();
    cli(root, &[], true);
    let first = report(root, &["--plan"], true);
    assert!(first["last_attempt"]["cargo_rebuild_dependency_changes"].is_null());
    assert_eq!(
        first["changed_dependencies_by_product"],
        serde_json::json!({})
    );
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_NET_OFFLINE", "true")
        .env("SYNTHETIC_VERSION", "untracked-value")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let last = &report(root, &["--status"], true)["last_attempt"];
    let worker = format!("worker{}", std::env::consts::EXE_SUFFIX);
    assert_eq!(last["cargo_products"][&worker], "built");
    assert_eq!(last["cargo_rebuild_dependency_changes"][&worker], 0);
    assert!(cli(root, &["--status"], true).contains("no recorded dependency changes"));
    assert!(!cli(root, &["--feedback"], true).contains("worker"));
}

#[test]
fn running_build_records_an_unfinished_phase() {
    let tmp = project();
    fs::write(
        tmp.path().join("build.rs"),
        r#"fn main() {
            let state = std::fs::read_to_string(".smart-build/receipt.last.json").unwrap();
            assert!(state.contains("\"phase\": \"cargo\""));
            assert!(state.contains("\"outcome\": \"unfinished\""));
        }"#,
    )
    .unwrap();
    cli(tmp.path(), &[], true);
}

#[test]
fn plan_separates_flags_build_scripts_and_compiler_drift() {
    let tmp = project();
    let root = tmp.path();
    cli(root, &[], true);
    let file = root.join(".smart-build/receipt.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    saved["origin"]["rustc"] = "other rustc".into();
    fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
    fs::write(root.join("build.rs"), "fn main() {}").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .args(["--plan", "--json"])
        .env("RUSTFLAGS", "--cfg=private_marker")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private_marker"));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["input_changes"]["environment"], 1);
    assert_eq!(plan["input_changes"]["build_script"], 1);
    assert_eq!(
        plan["plan"]["changed_rust_tools"],
        serde_json::json!(["rustc"])
    );
}

#[test]
fn cached_binary_cannot_certify_a_backdated_source_edit() {
    let tmp = project();
    let root = tmp.path();
    let source = root.join("src/main.rs");
    let before = source.metadata().unwrap().modified().unwrap();
    cli(root, &[], true);
    let proof = root.join(".smart-build/receipt.json");
    let original = fs::read(&proof).unwrap();
    fs::write(&source, r#"fn main(){println!("two");}"#).unwrap();
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(before)
        .unwrap();
    // Some toolchains notice content changes independently. Either rebuild or refuse.
    let output = Command::new(env!("CARGO_BIN_EXE_smart-build"))
        .current_dir(root)
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    if output.status.success() {
        let exe = root
            .join("target/release")
            .join(format!("worker{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(
            String::from_utf8_lossy(&Command::new(exe).output().unwrap().stdout).trim(),
            "two"
        );
    } else {
        assert!(String::from_utf8_lossy(&output.stderr).contains("changed dependencies"));
        assert_eq!(original, fs::read(proof).unwrap());
        let failure = report(root, &["--check"], false);
        assert_eq!(failure["last_attempt"]["reason"], "cargo_reuse");
        assert_eq!(failure["last_attempt"]["reused"], 0);
    }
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
fn installed_delivery_survives_evicted_build_products() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("SmartBuild.toml"),
        "bins=['Sample','worker']\n[app]\nname='Sample'\nidentifier='org.example.Sample'",
    )
    .unwrap();
    fs::create_dir(root.join("src/bin")).unwrap();
    fs::write(root.join("src/bin/Sample.rs"), "fn main() {}").unwrap();
    cli(root, &[], true);
    let check = ["--check", "--installed", "Sample.app"];
    let binary = root.join("target/release/worker");
    fs::write(&binary, "bad").unwrap();
    assert_eq!(report(root, &check, true)["artifacts"]["state"], "invalid");
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "artifact_mismatch"
    );
    fs::remove_file(&binary).unwrap();
    let partial = report(root, &check, true);
    assert_eq!(partial["artifacts"]["state"], "partial");
    assert_eq!(partial["artifacts"]["issues"][0]["component"], "worker");
    fs::remove_dir_all(root.join("target")).unwrap();
    for args in [&check[..], &["--status"], &["--plan"], &["--check"]] {
        let j = report(root, args, true);
        assert_eq!(j["status"], "verified");
        assert_eq!(j["artifacts"]["missing"], 2);
        assert_eq!(j["artifacts"]["state"], "missing");
        assert_eq!(j["artifacts_verified"], false);
        assert_eq!(j["bundle_verified"], true);
        assert!(j["bundle_files_verified"].as_u64().unwrap() > 1);
    }
    assert!(!root.join("target").exists());
    let stage = ["--stage", "--from-installed"];
    let receipt = root.join(".smart-build/app-Sample.json");
    let previous = fs::read(&receipt).unwrap();
    let log = cli(root, &stage, true);
    assert!(
        log.contains("Verified candidate") && log.contains("Reusing installed"),
        "{log}"
    );
    assert_eq!(fs::read(&receipt).unwrap(), previous);
    let staged = report(root, &check, true);
    assert_eq!(staged["last_attempt"]["reused"], 2);
    assert_eq!(
        staged["last_attempt"]["cargo_products"]["worker"],
        "installed"
    );
    assert_eq!(staged["last_attempt"]["built"], 0);
    assert!(!root.join("target").exists());
    let preview = Path::new(
        log.lines()
            .find_map(|l| l.strip_prefix("Verified candidate (not deployed): "))
            .unwrap(),
    )
    .parent()
    .unwrap();
    let name = preview.file_name().unwrap().to_str().unwrap();
    let prune = ["--prune-staged", name];
    let state = root.join(".smart-build");
    let backup = state.join("candidate-Backup");
    fs::create_dir(&backup).unwrap();
    fs::write(backup.join("keep"), "mine").unwrap();
    let listing = cli(root, &["--cache"], true);
    assert!(
        listing.contains("verified preview")
            && listing.contains("protected")
            && listing.contains("--prune-staged"),
        "{listing}"
    );
    cli(root, &["--prune-staged", "candidate-Backup"], false);
    cli(root, &["--prune-staged", "../Sample.app"], false);
    let changed = preview.join("Sample.app/extra");
    fs::write(&changed, "unexpected").unwrap();
    cli(root, &prune, false);
    fs::remove_file(&changed).unwrap();
    cli(root, &prune, true);
    assert!(!preview.exists());
    assert!(backup.join("keep").exists() && !root.join("target").exists());
    cli(root, &["--from-installed"], false);
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    assert!(cli(root, &stage, false).contains("inputs changed"));
    assert_eq!(report(root, &check, false)["status"], "inputs_changed");
    fs::write(root.join("src/main.rs"), r#"fn main(){println!("one");}"#).unwrap();
    fs::remove_file(root.join("Sample.app/Contents/MacOS/worker")).unwrap();
    assert_eq!(report(root, &check, false)["status"], "delivery_mismatch");
    assert_eq!(
        report(root, &check, false)["bundle_issue"]["reason"],
        "missing"
    );
    assert!(cli(root, &check, false).contains("worker"));
    assert!(cli(root, &stage, false).contains("worker"));
    assert_eq!(fs::read(&receipt).unwrap(), previous);
}

#[test]
fn preflight_error_has_private_events_without_a_build() {
    let tmp = project();
    let root = tmp.path();
    fs::write(root.join("SmartBuild.toml"), "private_canary = true").unwrap();
    cli(root, &["--events", "rejected.jsonl"], false);
    let text = fs::read_to_string(root.join("rejected.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(row["event"], "finish");
    assert_eq!(row["phase"], "preflight");
    assert_eq!(row["reason"], "recipe");
    assert!(!text.contains("private_canary"));
    assert!(cli(root, &["--feedback"], true).contains("no_history"));
    assert!(!root.join(".smart-build").exists());
    fs::create_dir(root.join(".smart-build")).unwrap();
    fs::write(root.join(".smart-build/receipt.json"), "private_canary").unwrap();
    let out = cli(root, &["--feedback"], true);
    assert!(out.contains("receipt_only") && !out.contains("private_canary"));
}

#[cfg(unix)]
#[test]
fn interrupted_cargo_retains_the_receipt_and_records_the_cause() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = project();
    let root = tmp.path();
    let mut recipe = "inputs=['src','Cargo.toml','Cargo.lock']\n".to_owned();
    if cfg!(target_os = "macos") {
        recipe.push_str("bins=['worker']\n[app]\nname='Demo'\nidentifier='test.example.demo'\nself_test=['test']");
    }
    fs::write(root.join("SmartBuild.toml"), recipe).unwrap();
    cli(root, &[], true);
    let receipt = root.join(if cfg!(target_os = "macos") {
        ".smart-build/app-Demo.json"
    } else {
        ".smart-build/receipt.json"
    });
    let original = fs::read(&receipt).unwrap();
    fs::write(root.join("src/main.rs"), "fn main(){}").unwrap();
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    let mock = tools.join("cargo");
    let path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    fs::remove_file(root.join(".smart-build/cargo.json")).unwrap();
    fs::remove_file(root.join("target/release/worker.d")).unwrap();
    fs::copy(
        root.join("target/release/worker"),
        root.join("target/release/another"),
    )
    .unwrap();
    for (name, action, reason) in [
        ("signal", "kill -TERM $$", "child_signal"),
        ("incomplete", "exit 0", "cargo_incomplete"),
        ("broken", "echo '{'", "cargo_stream"),
        (
            "late",
            r#"echo '{"reason":"build-finished","success":true}'
echo '{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"worker"},"fresh":true,"executable":"target/release/worker"}'"#,
            "cargo_stream",
        ),
        (
            "missing-fresh",
            r#"echo '{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"worker"},"executable":"target/release/worker"}'
echo '{"reason":"build-finished","success":true}'"#,
            "cargo_stream",
        ),
        (
            "missing-proof",
            r#"printf '{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"worker","src_path":"%s/src/main.rs"},"fresh":true,"executable":"%s/target/release/worker"}\n' "$PWD" "$PWD"
echo '{"reason":"build-finished","success":true}'"#,
            "cargo_reuse",
        ),
        (
            "wrong-product",
            r#"printf '{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"worker"},"fresh":false,"executable":"%s/target/release/another"}\n' "$PWD"
echo '{"reason":"build-finished","success":true}'"#,
            "cargo_stream",
        ),
        ("exit", "exit 42", "child_exit"),
    ] {
        fs::write(&mock,format!("#!/bin/sh\nif [ \"$1\" = metadata ]; then printf '{{\"target_directory\":\"%s/target\"}}\\n' \"$PWD\"; exit 0; fi\nif [ \"$1\" != build ]; then echo cargo; exit 0; fi\necho '    Blocking waiting for file lock on private_canary' >&2\n{action}\n")).unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o700)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(root)
            .env("PATH", &path)
            .args(["--events", name])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{name}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(reason) && stderr.contains("private_canary"),
            "{stderr}"
        );
        let text = fs::read_to_string(root.join(name)).unwrap();
        assert!(
            !text.contains("private_canary") && text.contains("lock_wait"),
            "{text}"
        );
        let row: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(row["event"], "finish");
        assert_eq!(row["reason"], reason);
        assert_eq!(row["detail"], "failed");
        if name == "signal" {
            assert_eq!(row["child"]["signal"], 15);
        }
        if name == "exit" {
            assert_eq!(row["child"]["code"], 42);
        }
        assert_eq!(fs::read(&receipt).unwrap(), original);
        cli(root, &["--verify"], true);
    }
    cli(root, &[], true);
    let other = tempfile::tempdir().unwrap();
    let args = ["--feedback", ".", other.path().to_str().unwrap()];
    let text = cli(root, &args, true);
    let feedback: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        !text.contains("worker")
            && !text.contains("private_canary")
            && !text.contains("started_unix_ms")
            && !text.contains("smart build ")
    );
    let target = &feedback["projects"][0]["targets"][0];
    assert_eq!(target["failed"], 8);
    assert_eq!(
        target["attempts"][0]["outcome"],
        if cfg!(target_os = "macos") {
            "deployed"
        } else {
            "verified"
        }
    );
    assert_eq!(target["attempts"][1]["cargo_lock_observed"], true);
    assert_eq!(feedback["projects"][1]["status"], "no_history");
    std::os::unix::fs::symlink(receipt, root.join(".smart-build/private_canary.last.json"))
        .unwrap();
    let text = cli(root, &args, false);
    assert!(
        text.contains("unreadable")
            && text.contains("no_history")
            && !text.contains("private_canary")
    );
}

#[test]
fn event_destination_cannot_overwrite_internal_state_or_pollute_an_app() {
    let tmp = project();
    let root = tmp.path();
    let state = root.join(".smart-build");
    fs::create_dir(&state).unwrap();
    fs::create_dir(root.join("Demo.app")).unwrap();
    for path in [".smart-build/cargo.json", "Demo.app/events.jsonl"] {
        cli(root, &["--events", path], false);
        assert!(!root.join(path).exists(), "{path}");
    }
    let recipe = root.join("SmartBuild.toml");
    fs::write(&recipe, "invalid").unwrap();
    cli(root, &["--events", ".smart-build/receipt.json"], false);
    assert!(!state.join("receipt.json").exists());
    fs::remove_file(recipe).unwrap();
    cli(root, &["--events", ".smart-build/session.jsonl"], true);
    cli(root, &["--check"], true);
}

#[test]
fn build_events_are_jsonl_and_cannot_overwrite_a_prior_log() {
    let tmp = project();
    let root = tmp.path();
    let args = ["--events", "build.jsonl", "-j", "2"];
    cli(root, &args, true);
    let log = root.join("build.jsonl");
    let text = fs::read_to_string(&log).unwrap();
    let rows = text
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        rows.iter().any(|x| x["phase"] == "cargo"
            && x["event"] == "cargo_built"
            && x["detail"] == "worker")
    );
    assert_eq!(rows.last().unwrap()["detail"], "verified");
    let budget = &rows.iter().find(|x| x["event"] == "budget").unwrap()["budget"];
    assert_eq!(budget["requested"], 2);
    assert!(matches!(budget["effective"].as_u64(), Some(1 | 2)));
    let recorded = report(root, &["--status"], true);
    assert_eq!(&recorded["last_attempt"]["budgets"][0][1], budget);
    assert!(
        recorded["verification_scope"]
            .as_str()
            .unwrap()
            .contains("External packaging")
    );
    assert!(!text.contains("smart build "));
    cli(root, &args, false);
    assert_eq!(fs::read_to_string(log).unwrap(), text);
    cli(root, &["--events", "other.jsonl", "--status"], false);
    assert!(!root.join("other.jsonl").exists());
    assert!(rows.iter().all(|r| r["remaining_ms"].is_null()));

    fs::write(root.join("src/main.rs"), "fn main(){println!(\"warm\");}").unwrap();
    cli(root, &[], true);
    let last = root.join(".smart-build/receipt.last.json");
    let mut history: serde_json::Value = serde_json::from_slice(&fs::read(&last).unwrap()).unwrap();
    let sample = serde_json::json!({"profile":history["profile"],"elapsed_ms":12000,"cargo_ms":100,"input_changes":{"rust":1},"built":0,"reused":1});
    history["samples"] = serde_json::json!([sample, sample]);
    fs::write(last, history.to_string()).unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main(){println!(\"changed\");}",
    )
    .unwrap();
    assert_eq!(
        report(root, &["--plan"], true)["plan"]["estimate"]["median_ms"],
        12000
    );
    cli(root, &["--events", "eta.jsonl"], true);
    let events = fs::read_to_string(root.join("eta.jsonl")).unwrap();
    let mut rows = events
        .lines()
        .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap());
    assert!(rows.next().unwrap()["remaining_ms"].as_u64().is_some());
    assert!(rows.find(|r| r["event"] == "cargo_built").unwrap()["remaining_ms"].is_null());
    assert!(rows.all(|r| r["remaining_ms"].is_null()));
}

#[test]
fn explicit_inputs_keep_the_manifest_and_effective_target_location() {
    let tmp = project();
    let root = tmp.path();
    fs::write(root.join("SmartBuild.toml"), "inputs=['src']").unwrap();
    cli(root, &[], true);
    let manifest = root.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{original}\n[profile.release]\nopt-level=1\n"),
    )
    .unwrap();
    assert_eq!(
        report(root, &["--check"], false)["input_changes"]["manifest"],
        1
    );
    fs::write(&manifest, &original).unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    let config = root.join(".cargo/config.toml");
    fs::write(&config, "[env]\nDEMO_MESSAGE = 'private_canary'").unwrap();
    let status = report(root, &["--check"], false);
    assert_eq!(status["input_changes"]["configuration"], 1);
    assert!(!status.to_string().contains("private_canary"));
    fs::remove_file(config).unwrap();
    let target_check = || {
        Command::new(env!("CARGO_BIN_EXE_smart-build"))
            .current_dir(root)
            .env("CARGO_TARGET_DIR", "private_canary")
            .args(["--check", "--json"])
            .output()
            .unwrap()
    };
    let changed = target_check();
    assert_eq!(changed.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&changed.stdout).contains("private_canary"));
    fs::write(
        root.join("SmartBuild.toml"),
        "inputs=['src']\ntarget_dir='target'",
    )
    .unwrap();
    cli(root, &[], true);
    assert!(target_check().status.success());
}

#[cfg(target_os = "macos")]
#[test]
fn installed_reuse_checks_embedded_files_even_when_target_is_gone() {
    let tmp = project();
    let root = tmp.path();
    let manifest = root.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{original}\n[workspace.metadata.smart-build]\nreuse-after-clean=true\n"),
    )
    .unwrap();
    fs::write(root.join("SmartBuild.toml"), "inputs=['Cargo.toml','Cargo.lock','src']\nbins=['worker']\n[app]\nname='Demo'\nidentifier='test.example.demo'").unwrap();
    let file = root.join("message.txt");
    fs::write(&file, "one").unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){println!("{}", include_str!("../message.txt"));}"#,
    )
    .unwrap();
    cli(root, &[], true);
    fs::remove_dir_all(root.join("target")).unwrap();
    cli(root, &["--check", "--installed", "Demo.app"], true);
    fs::write(&file, "two").unwrap();
    let plan = report(root, &["--plan"], true);
    assert_eq!(plan["status"], "inputs_changed");
    assert_eq!(
        plan["plan"]["decision"]["cargo_check"],
        serde_json::json!(["worker"])
    );
    cli(root, &["--stage", "--from-installed"], false);
    cli(root, &["--stage", "--from-installed=rust"], false);
    assert!(!root.join("target").exists());
    cli(root, &[], true);
    cli(root, &["--check", "--installed", "Demo.app"], true);
    assert_eq!(
        Command::new(root.join("Demo.app/Contents/MacOS/Demo"))
            .output()
            .unwrap()
            .stdout,
        b"two\n"
    );
}

#[test]
fn legacy_receipt_expands_to_the_cargo_dependency_set_on_normal_build() {
    let tmp = project();
    let root = tmp.path();
    let asset = "title\u{2003}v1.txt";
    fs::write(root.join(asset), "one").unwrap();
    fs::write(
        root.join("src/main.rs"),
        format!(r#"fn main(){{println!("{{}}", include_str!("../{asset}"));}}"#),
    )
    .unwrap();
    cli(root, &[], true);
    let state = root.join(".smart-build");
    let receipt = state.join("receipt.json");
    let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("evidence");
    fs::write(&receipt, old.to_string()).unwrap();
    assert_eq!(report(root, &["--check"], false)["reason"], "receipt");
    old.as_object_mut().unwrap().remove("schema");
    for key in ["inputs", "consumers"] {
        assert!(old[key].as_object_mut().unwrap().remove(asset).is_some());
    }
    fs::write(&receipt, old.to_string()).unwrap();
    fs::remove_file(state.join("cargo.json")).unwrap();
    cli(root, &["--verify"], true);
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "inputs_changed"
    );
    cli(root, &[], true);
    cli(root, &["--check"], true);
    fs::write(root.join(asset), "two").unwrap();
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "inputs_changed"
    );
}

#[test]
fn cargo_observed_files_survive_cache_cleanup_and_stop_tracking_after_removal() {
    let tmp = project();
    let root = tmp.path();
    let file = root.join("extra data/message.txt");
    fs::create_dir(file.parent().unwrap()).unwrap();
    fs::write(&file, "one").unwrap();
    let main = root.join("src/main.rs");
    fs::write(
        &main,
        r#"fn main(){println!("{}",include_str!("../extra data/message.txt"));}"#,
    )
    .unwrap();
    cli(root, &[], true);
    fs::write(root.join("extra data/notes.md"), "ignored").unwrap();
    cli(root, &["--check"], true);
    fs::write(&file, "two").unwrap();
    let worker = format!("worker{}", std::env::consts::EXE_SUFFIX);
    let plan = report(root, &["--plan"], true);
    assert_eq!(plan["status"], "inputs_changed");
    assert_eq!(plan["changed_dependencies_by_product"][&worker], 1);
    cli(root, &["--verify"], true);
    cli(root, &["--check"], false);
    cli(root, &[], true);
    let exe = root.join("target/release").join(&worker);
    assert_eq!(Command::new(&exe).output().unwrap().stdout, b"two\n");
    fs::remove_file(exe.with_extension("d")).unwrap();
    fs::remove_file(&file).unwrap();
    assert_eq!(
        report(root, &["--check"], false)["status"],
        "inputs_changed"
    );
    fs::write(&file, "two").unwrap();
    fs::write(&main, "fn main(){}").unwrap();
    cli(root, &[], true);
    fs::write(&file, "three").unwrap();
    cli(root, &["--check"], true);
}

#[test]
fn plan_tracks_embedded_templates_and_rule_sources_but_not_notes() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("SmartBuild.toml"),
        "inputs=['src','Cargo.toml','Cargo.lock','assets','rules']",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"),r#"fn main(){println!("{} {}",include_str!("../assets/template"),include_str!("../rules/list"));}"#).unwrap();
    for file in ["assets/template", "rules/list"] {
        let p = root.join(file);
        fs::create_dir(p.parent().unwrap()).unwrap();
        fs::write(p, "original").unwrap();
    }
    cli(root, &[], true);
    fs::write(root.join("notes.md"), "edit").unwrap();
    cli(root, &["--check"], true);
    for file in ["assets/template", "rules/list"] {
        fs::write(root.join(file), "updated").unwrap();
        let plan = report(root, &["--plan"], true);
        assert_eq!(plan["status"], "inputs_changed");
        let impact = plan["plan"]["impact"].as_object().unwrap();
        assert_eq!(impact.len(), 1, "{impact:?}");
        let (changed, consumers) = impact.iter().next().unwrap();
        assert_eq!(Path::new(changed), Path::new(file));
        let worker = format!("worker{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(consumers, &serde_json::json!([worker]));
        cli(root, &["--check"], false);
        cli(root, &[], true);
        cli(root, &["--check"], true);
    }
}

#[test]
fn worktree_status_distinguishes_dirty_build_inputs_from_later_edits() {
    let tmp = project();
    let root = tmp.path();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(root)
                .env("GIT_CONFIG_GLOBAL", root.join("empty.config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid"
                ])
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    fs::write(root.join("notes.md"), "notes").unwrap();
    git(&["add", "Cargo.toml", "Cargo.lock", "src", "notes.md"]);
    git(&["commit", "-qm", "fixture"]);
    let lock = root.join("Cargo.lock");
    let content = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, format!("{content}\n# test\n")).unwrap();
    fs::write(root.join("notes.md"), "unrelated").unwrap();
    cli(root, &[], true);
    let built = report(root, &["--check"], true);
    assert_eq!(built["built_from"]["git"]["changed_inputs"], 1);
    assert_eq!(built["built_from"]["git"]["other_tracked_changes"], 1);
    let plan = report(root, &["--plan"], true);
    assert_eq!(
        plan["plan"]["tracked_outside_snapshot"],
        serde_json::json!(["notes.md"])
    );
    assert!(plan["plan"]["estimate_unavailable"].is_string());
    assert!(
        !fs::read_to_string(root.join(".smart-build/receipt.json"))
            .unwrap()
            .contains("notes.md")
    );
    assert_eq!(built["built_from"]["git"]["cargo_lock_modified"], true);
    fs::write(&lock, content).unwrap();
    let changed = report(root, &["--check"], false);
    assert_eq!(changed["worktree"]["cargo_lock_modified"], false);
    assert_eq!(changed["built_from"], built["built_from"]);
}

#[test]
fn builder_minimum_allows_compatible_releases_without_a_git_pin() {
    let tmp = project();
    let root = tmp.path();
    let cfg = root.join("SmartBuild.toml");
    for invalid in ["999.0.0", "1", "0.5.0-rc1", "0.05.0", "+0.1.2"] {
        fs::write(&cfg, format!("minimum_smart_build='{invalid}'")).unwrap();
        assert_eq!(
            report(root, &["--plan"], false)["reason"],
            "builder_version"
        );
        assert!(!root.join(".smart-build").exists());
    }
    fs::write(&cfg, "minimum_smart_build='0.5.0'").unwrap();
    cli(root, &[], true);
    assert!(!root.join("SmartBuild.lock").exists());
    let check = report(root, &["--check"], true);
    assert_eq!(check["builder_policy"]["minimum"], "0.5.0");
    assert_eq!(check["builder_policy"]["pinned"], false);
}

#[cfg(target_os = "macos")]
#[test]
fn completed_bins_survive_a_later_cdylib_failure() {
    let tmp = project();
    let root = tmp.path();
    fs::create_dir_all(root.join("helper/src")).unwrap();
    let lib = root.join("helper/src/lib.rs");
    fs::write(&lib, "pub fn value() -> u8 { 1 }").unwrap();
    fs::write(
        root.join("helper/Cargo.toml"),
        "[package]\nname='helper'\nversion='0.1.0'\nedition='2021'",
    )
    .unwrap();
    fs::write(root.join("Cargo.toml"), "[package]\nname='worker'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['helper']").unwrap();
    fs::write(root.join("SmartBuild.toml"), "bins=['worker']\npackages=['worker']\ncdylib='helper'\n[app]\nname='Demo'\nidentifier='org.example.Demo'\n[app.macos]\nlibrary_in_resources=true").unwrap();
    assert!(
        Command::new("cargo")
            .current_dir(root)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap()
            .success()
    );
    cli(root, &[], true);
    let receipt = root.join(".smart-build/app-Demo.json");
    let prior = fs::read(&receipt).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() { println!(\"two\"); }").unwrap();
    fs::write(&lib, "compile_error!(\"fixture\");").unwrap();
    assert!(cli(root, &[], false).contains("fixture"));
    let failed = report(root, &["--status"], true);
    assert_eq!(failed["last_attempt"]["phase"], "cargo_library");
    assert_eq!(failed["last_attempt"]["cargo_products"]["worker"], "built");
    assert_eq!(fs::read(&receipt).unwrap(), prior);
    fs::write(&lib, "pub fn value() -> u8 { 2 }").unwrap();
    assert!(cli(root, &[], true).contains("cached: worker"));
    cli(root, &["--check"], true);
    cli(root, &["--stage", "--from-installed"], true);
}

#[cfg(target_os = "macos")]
#[test]
fn installed_rust_survives_gui_changes_but_not_shared_inputs() {
    let tmp = project();
    let root = tmp.path();
    fs::write(
        root.join("SmartBuild.toml"),
        r#"bins=['worker']
inputs=['src','Cargo.toml','Cargo.lock']
[app]
name='Demo'
identifier='test.example.reuse'
swift=['main.swift']
resources=['badge','shared']
self_test=['--self-test']"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { println!("{}",include_str!("../shared")); }"#,
    )
    .unwrap();
    fs::write(root.join("badge"), "first").unwrap();
    fs::write(root.join("shared"), "original").unwrap();
    fs::write(root.join("main.swift"), "print(\"host one\")").unwrap();
    cli(root, &[], true);
    let receipt = root.join(".smart-build/app-Demo.json");
    let before = fs::read(&receipt).unwrap();
    fs::remove_dir_all(root.join("target")).unwrap();
    let args = ["--stage", "--from-installed=rust"];
    fs::write(root.join("badge"), "second").unwrap();
    let log = cli(root, &args, true);
    assert!(
        log.contains("cached: Swift host") && log.contains("host one"),
        "{log}"
    );
    fs::write(root.join("main.swift"), "print(\"host two\")").unwrap();
    assert!(cli(root, &["--stage", "--from-installed"], false).contains("inputs changed"));
    let log = cli(root, &args, true);
    assert!(
        log.contains("Compiling Swift") && log.contains("host two"),
        "{log}"
    );
    let status = report(root, &["--status"], true);
    assert_eq!(
        status["last_attempt"]["cargo_products"]["worker"],
        "installed"
    );
    assert_eq!(status["last_attempt"]["built"], 1);
    assert_eq!(status["last_attempt"]["self_test_passed"], true);
    fs::write(root.join("shared"), "changed").unwrap();
    assert!(cli(root, &args, false).contains("cannot be isolated from Rust"));
    fs::write(root.join("shared"), "original").unwrap();
    fs::write(root.join("src/main.rs"), "fn main(){}").unwrap();
    assert!(cli(root, &args, false).contains("cannot be isolated from Rust"));
    assert_eq!(fs::read(&receipt).unwrap(), before);
    assert!(!root.join("target").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn evicted_workers_are_selected_by_cargo_evidence_and_revision_policy() {
    let tmp = project();
    let root = tmp.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    fs::create_dir(root.join("src/bin")).unwrap();
    fs::write(
        root.join("src/bin/aux.rs"),
        "#[path=\"../private.rs\"] mod private; fn main(){ private::run(); }",
    )
    .unwrap();
    fs::write(
        root.join("src/private.rs"),
        "pub fn run(){println!(\"first\");}",
    )
    .unwrap();
    let manifest = root.join("Cargo.toml");
    fs::write(
        root.join("Info.plist"),
        r#"<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>worker</string>
<key>CFBundleIdentifier</key><string>org.example.selective</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>SyntheticRevision</key><string>dev</string>
</dict></plist>"#,
    )
    .unwrap();
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{original}\n[workspace.metadata.smart-build]\nreuse-after-clean=true\nbundle-only-revision=true\n")).unwrap();
    fs::write(root.join("SmartBuild.toml"),
        "inputs=['Cargo.toml','Cargo.lock','src']\nbins=['worker','aux']\n[app]\nname='Demo'\nexecutable='worker'\nidentifier='org.example.selective'\nself_test=['check']\n[app.macos]\nplist='Info.plist'\nrevision_key='SyntheticRevision'\n[app.macos.worker_names]\naux='other'").unwrap();
    git(&["add", "src", "SmartBuild.toml", "Cargo.toml", "Cargo.lock"]);
    git(&["commit", "-qm", "first"]);
    cli(root, &[], true);
    let target = root.join("target");
    let initial = report(root, &["--plan"], true);
    let plan = &initial["plan"]["decision"];
    assert_eq!(plan["action"], "up_to_date", "{initial}");
    assert_eq!(plan["cargo_check"], serde_json::json!(["aux", "worker"]));
    assert_eq!(plan["self_test"], false);
    assert_eq!(plan["deploy"], false);
    assert_eq!(plan["sign"], false);
    fs::remove_dir_all(&target).unwrap();
    let app = root.join("Demo.app/Contents/MacOS");
    let aux = app.join("other");
    let installed = fs::read(&aux).unwrap();
    git(&["commit", "-qm", "notes", "--allow-empty"]);
    let args = ["--stage", "--from-installed=rust"];
    cli(root, &["--stage", "--from-installed"], false);
    cli(root, &args, true);
    cli(root, &[], true);
    let r = report(root, &["--check"], true);
    assert_eq!(r["source_revision"], r["installed_revision"]);
    assert_eq!(r["last_attempt"]["self_test_passed"], true);
    assert_eq!(r["artifacts"]["missing"], 2);
    let after = report(root, &["--plan"], true);
    assert_eq!(
        after["plan"]["decision"]["cargo_check"],
        serde_json::json!([])
    );
    assert_eq!(
        after["plan"]["decision"]["reuse"],
        serde_json::json!(["aux", "worker"])
    );
    assert!(!target.exists());
    let path = root.join(".smart-build/app-Demo.json");
    let receipt = fs::read(&path).unwrap();
    let mut damaged: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    damaged["consumers"]
        .as_object_mut()
        .unwrap()
        .remove("src/private.rs")
        .unwrap();
    fs::write(&path, damaged.to_string()).unwrap();
    assert!(cli(root, &args, false).contains("inconsistent dependency evidence"));
    fs::write(&path, receipt).unwrap();
    fs::write(
        root.join("src/private.rs"),
        "pub fn run(){println!(\"updated\");}",
    )
    .unwrap();
    let forecast = report(root, &["--plan"], true);
    assert_eq!(
        forecast["plan"]["impact"]["src/private.rs"],
        serde_json::json!(["aux"])
    );
    assert_eq!(
        forecast["plan"]["decision"]["reuse"],
        serde_json::json!(["worker"])
    );
    assert_eq!(
        forecast["plan"]["decision"]["cargo_check"],
        serde_json::json!(["aux"])
    );
    assert!(!target.exists());
    cli(root, &args, true);
    assert_eq!(fs::read(&aux).unwrap(), installed);
    assert!(target.join("release/aux").exists());
    assert!(!target.join("release/worker").exists());
    let staged = report(root, &["--status"], true);
    assert_eq!(staged["last_attempt"]["cargo_products"]["aux"], "built");
    assert_eq!(
        staged["last_attempt"]["cargo_products"]["worker"],
        "installed"
    );
    cli(root, &[], true);
    let status = report(root, &["--check"], true);
    assert_eq!(
        status["last_attempt"]["cargo_products"]["worker"],
        "installed"
    );
    assert_eq!(status["artifacts"]["missing"], 1);
    assert_eq!(status["artifacts"]["verified"], 1);
    assert_eq!(Command::new(&aux).output().unwrap().stdout, b"updated\n");
    assert!(Command::new(app.join("worker")).status().unwrap().success());
    fs::write(root.join("src/new.rs"), "pub fn f(){}").unwrap();
    cli(root, &args, false);
    cli(root, &[], true);
    assert_eq!(report(root, &["--check"], true)["artifacts"]["verified"], 2);
    fs::write(&manifest, &original).unwrap();
    cli(root, &[], true);
    fs::remove_dir_all(&target).unwrap();
    git(&["commit", "-qm", "unscoped", "--allow-empty"]);
    cli(root, &args, false);
    cli(root, &[], true);
    assert!(target.join("release/worker").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn shared_module_keeps_the_independent_worker_after_eviction() {
    let tmp = project();
    let root = tmp.path();
    fs::create_dir(root.join("src/bin")).unwrap();
    for name in ["left", "right"] {
        fs::write(
            root.join(format!("src/bin/{name}.rs")),
            "#[path=\"../common.rs\"] mod shared; fn main(){shared::run()}",
        )
        .unwrap();
    }
    let shared = root.join("src/common.rs");
    fs::write(&shared, "pub fn run(){}").unwrap();
    let manifest = root.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{original}\n[workspace.metadata.smart-build]\nreuse-after-clean=true\n"),
    )
    .unwrap();
    fs::write(root.join("SmartBuild.toml"), "inputs=['Cargo.toml','Cargo.lock','src']\nbins=['worker','left','right']\n[app]\nname='Demo'\nexecutable='worker'\nidentifier='org.example.shared'").unwrap();
    cli(root, &[], true);
    fs::remove_dir_all(root.join("target")).unwrap();
    fs::write(shared, "pub fn run(){println!(\"changed\");}").unwrap();
    let before = report(root, &["--plan"], true);
    let decision = &before["plan"]["decision"];
    assert_eq!(
        decision["cargo_check"],
        serde_json::json!(["left", "right"])
    );
    assert_eq!(decision["reuse"], serde_json::json!(["worker"]));
    cli(root, &[], true);
    let after = report(root, &["--check"], true);
    assert_eq!(
        after["last_attempt"]["cargo_products"],
        serde_json::json!({"left":"built","right":"built","worker":"installed"})
    );
    assert!(!root.join("target/release/worker").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn helper_failure_blocks_publication_even_when_host_reports_timings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("Helper")).unwrap();
    fs::write(root.join("main.swift"),r##"import Foundation
let file = URL(fileURLWithPath: ProcessInfo.processInfo.environment["TMPDIR"]!).appendingPathComponent("self-test-timings.json")
try! Data(#"{"layout":13}"#.utf8).write(to:file)"##).unwrap();
    let helper = root.join("Helper/main.swift");
    fs::write(&helper, "print(1)").unwrap();
    fs::write(
        root.join("Helper/Info.plist"),
        r#"<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>TestHelper</string>
<key>CFBundleIdentifier</key><string>org.example.helper</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>"#,
    )
    .unwrap();
    fs::write(root.join("SmartBuild.toml"),"[app]\nname='Demo'\nidentifier='org.example.host'\nswift=['main.swift']\nself_test=['test']\n[[app.macos.helpers]]\nname='Helper'\nplist='Helper/Info.plist'\nswift=['Helper/main.swift']\nself_test=['test']").unwrap();
    cli(root, &[], true);
    let after = report(root, &["--check"], true);
    assert_eq!(after["last_attempt"]["self_test_ms"]["host.layout"], 13);
    let previous =
        fs::read(root.join("Demo.app/Contents/Helpers/Helper.app/Contents/MacOS/TestHelper"))
            .unwrap();
    fs::write(helper, "import Darwin\nexit(8)").unwrap();
    assert!(cli(root, &[], false).contains("Helper self-test failed"));
    assert_eq!(
        fs::read(root.join("Demo.app/Contents/Helpers/Helper.app/Contents/MacOS/TestHelper"))
            .unwrap(),
        previous
    );
    assert_eq!(
        report(root, &["--status"], true)["last_attempt"]["self_test_passed"],
        false
    );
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
    let staged = cli(root, &["--stage", "--from-installed"], true);
    assert!(staged.contains("cached: Swift host") && staged.contains("Running Demo self-test"));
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
    assert_eq!(
        report(root, &["--plan"], true)["status"],
        "delivery_mismatch"
    );
    assert!(cli(root, &["--plan"], true).contains("Delivery needs attention"));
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
        "bins=['worker']\n[app]\nname='Running'\nidentifier='test.example.running'\nself_test=['test']",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){
        if std::env::args().nth(1).is_some() { return; }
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
    assert_eq!(
        report(root, &["--status"], true)["runtime"],
        "process_observed"
    );
    fs::write(
        root.join("src/main.rs"),
        r#"fn main(){
        assert!(!std::path::Path::new("checked").exists(), "self-test ran twice");
        std::fs::write("checked","").unwrap();
    }"#,
    )
    .unwrap();
    let out = cli(root, &[], false);
    assert!(out.contains("deployment deferred"), "{out}");
    let status = report(root, &["--status"], true);
    assert_eq!(status["last_attempt"]["reason"], "app_coordination");
    assert!(cli(root, &["--status"], true).contains("Check app activity"));
    let ticket: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(".smart-build/retry-Running.json")).unwrap())
            .unwrap();
    let extra = root
        .join(".smart-build")
        .join(ticket["candidate"].as_str().unwrap())
        .join("Running.app/extra");
    fs::write(&extra, "unexpected content").unwrap();
    fs::remove_file(root.join("checked")).unwrap();
    let rejected = cli(root, &[], false);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        rejected.contains("Candidate cannot be reused") && rejected.contains("deployment deferred"),
        "{rejected}"
    );
    assert!(extra.exists());
    assert_eq!(fs::read(&host).unwrap(), prior);
    assert_eq!(fs::read(&receipt).unwrap(), prior_receipt);
    assert!(root.join("checked").exists());
    let retry = cli(root, &[], true);
    assert!(
        retry.contains("Resuming verified candidate") && retry.contains("Deployed"),
        "{retry}"
    );
    assert!(!retry.contains("Running Running self-test"));
    assert!(!root.join(".smart-build/retry-Running.json").exists());
    assert_ne!(fs::read(&host).unwrap(), prior);
    let status = report(root, &["--check"], true);
    assert_eq!(status["last_attempt"]["publication_resumed"], true);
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
        let blocked = report(&nested, &["--status"], false);
        assert_eq!(blocked["status"], "blocked");
        assert_eq!(blocked["reason"], "builder_pin");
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
