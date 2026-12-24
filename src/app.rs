use super::*;
mod checkpoint;
pub(crate) mod recovery;
mod retry;
pub(crate) mod reuse;
pub(crate) mod staged;
use crate::{publish::publish_app_bundle, uuid::macho_image_ids};
use std::os::unix::fs::PermissionsExt;

pub fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("start {:?}", cmd.get_program()))?;
    ensure!(
        status.success(),
        "{:?} returned {status}",
        cmd.get_program()
    );
    Ok(())
}

pub fn verify(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected a real bundle directory"
    );
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(path))
}

pub fn audit(e: &External) -> Result<()> {
    verify(&e.bundle)?;
    for (member, source) in &e.images {
        let expected = macho_image_ids(source)
            .with_context(|| format!("read UUID of {}", source.display()))?;
        ensure!(
            macho_image_ids(&e.bundle.join(member)).as_ref() == Some(&expected),
            "image mismatch: {}",
            member.display()
        );
    }
    Ok(())
}

fn recorded_files(path: &Path, old: &Receipt) -> Hashes {
    old.outputs
        .iter()
        .filter(|(p, _)| p.starts_with(path))
        .map(|(p, h)| (p.clone(), h.clone()))
        .collect()
}

fn owned(path: &Path, old: Option<&Receipt>) -> Result<bool> {
    match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
        Ok(meta) => {
            ensure!(meta.is_dir(), "refusing non-directory destination");
            let old = old.context("refusing to replace an existing app without a receipt")?;
            let recorded = recorded_files(path, old);
            ensure!(
                !recorded.is_empty() && snapshot([path.to_owned()])? == recorded,
                "existing app changed or unmanaged; preserving it"
            );
            Ok(true)
        }
    }
}

pub fn verify_at(a: &Bundle, old: &Receipt, path: &Path) -> Result<Option<String>> {
    let root = a.destination();
    ensure!(
        path.symlink_metadata()
            .context("managed app missing")?
            .is_dir(),
        "invalid managed app directory"
    );
    let expected = recorded_files(&root, old);
    ensure!(!expected.is_empty(), "no installed files in receipt");
    let actual = relocated(path, &root)?;
    for (file, hash) in &expected {
        let reason = match actual.get(file) {
            None => "missing",
            Some(value) if value != hash => "changed",
            _ => continue,
        };
        anyhow::bail!(inspection::Issue {
            component: file.display().to_string(),
            reason
        });
    }
    if let Some(extra) = actual.keys().find(|file| !expected.contains_key(*file)) {
        anyhow::bail!(inspection::Issue {
            component: extra.display().to_string(),
            reason: "unexpected"
        });
    }
    verify_executables(path, a, old)?;
    verify(path)?;
    let info = native::plist(&path.join("Contents/Info.plist"))?;
    ensure!(
        native::string(&info, "CFBundleIdentifier")? == a.identifier
            && native::string(&info, "CFBundleExecutable")? == a.executable(),
        "installed bundle identity mismatch"
    );
    if let Some(key) = &a.macos.revision_key {
        let installed = native::string(&info, key)?;
        ensure!(
            old.inputs
                .get(Path::new("<revision>"))
                .is_some_and(|s| s == installed),
            "installed revision differs from its build receipt"
        );
        return Ok(Some(installed.into()));
    }
    Ok(None)
}

fn verify_executables(path: &Path, a: &Bundle, old: &Receipt) -> Result<()> {
    check_executable(&path.join("Contents/MacOS").join(a.executable()))?;
    let root = a.destination();
    for exe in &old.executables {
        if let Ok(member) = exe.strip_prefix(&root) {
            check_executable(&path.join(member))?;
        }
    }
    Ok(())
}

pub fn swift_toolchain() -> Result<String> {
    let mut hash = blake3::Hasher::new();
    for args in [
        &["--find", "swiftc"][..],
        &["swiftc", "--version"],
        &["--show-sdk-path"],
    ] {
        let output = Command::new("/usr/bin/xcrun").args(args).output()?;
        ensure!(output.status.success(), "cannot identify Swift toolchain");
        hash.update(&output.stdout);
    }
    for key in ["MACOSX_DEPLOYMENT_TARGET", "SDKROOT", "DEVELOPER_DIR"] {
        hash.update(key.as_bytes());
        hash.update(std::env::var_os(key).unwrap_or_default().as_encoded_bytes());
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn check_image(from: &Path, to: &Path) -> Result<()> {
    let ids = macho_image_ids(from).with_context(|| format!("read UUID of {}", from.display()))?;
    ensure!(
        macho_image_ids(to).as_ref() == Some(&ids),
        "signed image differs from {}",
        from.display()
    );
    Ok(())
}

fn worker_path(a: &Bundle, contents: &Path, name: &str) -> PathBuf {
    let dir = if a.macos.workers_in_resources {
        "Resources"
    } else {
        "MacOS"
    };
    let filename = a.macos.worker_names.get(name).map_or(name, String::as_str);
    contents.join(dir).join(filename)
}

// Check the bytes actually copied before signing or running the private candidate.
fn copy_binary(src: &Path, dest: &Path, expected: &Hashes) -> Result<()> {
    fs::copy(src, dest)?;

    ensure!(
        expected.get(src) == Some(&hash_file(dest)?),
        "component changed during copy: {}",
        src.display()
    );
    Ok(())
}

fn install_binary(
    a: &Bundle,
    expected: &Hashes,
    src: &Path,
    dest: &Path,
    entitled: bool,
    attempt: &mut Attempt,
) -> Result<()> {
    ensure!(!dest.try_exists()?, "duplicate binary: {}", dest.display());
    copy_binary(src, dest, expected)?;
    attempt.phase("signing");
    a.macos.sign(dest, entitled)?;
    attempt.phase("verification");
    verify_signature(dest)?;
    check_image(src, dest)?;
    attempt.phase("packaging");
    Ok(())
}

fn verify_signature(path: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(path))
}

fn test(a: &Bundle, staged: &Path, host: &Path, attempt: &mut Attempt) -> Result<()> {
    let timings = &mut attempt.data.self_test_ms;
    let started = std::time::Instant::now();
    let root = tempfile::Builder::new()
        .prefix("self-test-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(STATE)?;
    let temp = root.path().canonicalize()?;
    let state = temp.join("state");
    fs::create_dir(&state)?;
    let mut exe = host.to_owned();
    if let Some(id) = &a.macos.test_identifier {
        let qa = temp.join("Test.app");
        let contents = qa.join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        exe = contents.join("MacOS").join(a.executable());
        fs::copy(host, &exe)?;
        let info = contents.join("Info.plist");
        fs::copy(staged.join("Contents/Info.plist"), &info)?;
        std::os::unix::fs::symlink(
            staged.join("Contents/Resources").canonicalize()?,
            contents.join("Resources"),
        )?;
        run(Command::new("/usr/bin/plutil")
            .args(["-replace", "LSBackgroundOnly", "-bool", "true"])
            .arg(&info))?;
        run(Command::new("/usr/bin/plutil")
            .args(["-replace", "CFBundleIdentifier", "-string", id])
            .arg(&info))?;
        run(Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(qa))?;
        check_image(host, &exe)?;
    }
    let mut cmd = Command::new(exe);
    cmd.args(&a.self_test)
        .env("SMART_BUILD_SELF_TEST_TIMINGS", "1");
    timings.insert("setup".into(), started.elapsed().as_millis() as u64);
    run_test(a, &a.name, cmd, &state, timings)?;
    let detail = state.join("self-test-timings.json");
    if detail.try_exists().unwrap_or(true) {
        match test_detail(&detail) {
            Ok(values) => timings.extend(values.into_iter().map(|(k, v)| (format!("host.{k}"), v))),
            Err(_) => diagnostic!("Warning: invalid self-test timings ignored"),
        }
    }
    for (i, h) in a
        .macos
        .helpers
        .iter()
        .enumerate()
        .filter(|(_, h)| !h.self_test.is_empty())
    {
        let contents = staged
            .join("Contents/Helpers")
            .join(format!("{}.app", h.name))
            .join("Contents");
        let info = native::plist(&contents.join("Info.plist"))?;
        let name = native::string(&info, "CFBundleExecutable")?;
        component(name)?;
        let mut cmd = Command::new(contents.join("MacOS").join(name));
        cmd.args(&h.self_test);
        let isolated = temp.join(format!("helper-{i}"));
        fs::create_dir(&isolated)?;
        run_test(a, &h.name, cmd, &isolated, timings)?;
    }
    Ok(())
}

fn test_detail(path: &Path) -> Result<BTreeMap<String, u64>> {
    use std::io::Read;
    ensure!(path.symlink_metadata()?.is_file(), "expected a timing file");
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(16385).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16384, "oversize timing report");
    let values: BTreeMap<String, u64> = serde_json::from_slice(&bytes)?;
    ensure!(
        values.len() <= 64
            && values.keys().all(|k| (1..=64).contains(&k.len())
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))),
        "invalid timing labels"
    );
    Ok(values)
}

fn run_test(
    a: &Bundle,
    name: &str,
    mut cmd: Command,
    state: &Path,
    timings: &mut BTreeMap<String, u64>,
) -> Result<()> {
    cmd.env("TMPDIR", state);
    for key in &a.macos.test_state_env {
        cmd.env(key, state);
    }
    buildln!("Running {name} self-test");
    let spawn = std::time::Instant::now();
    let mut child = cmd.spawn()?;
    timings.insert(format!("{name}.spawn"), spawn.elapsed().as_millis() as u64);
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            timings.insert(format!("{name}.run"), start.elapsed().as_millis() as u64);
            ensure!(status.success(), "{name} self-test failed: {status}");
            return Ok(());
        }
        if start.elapsed().as_secs() >= 60 {
            let _ = child.kill();
            child.wait()?;
            anyhow::bail!("candidate self-test exceeded 60 seconds");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn assemble(
    a: &Bundle,
    products: &cargo::Products,
    expected: &Hashes,
    staged: &Path,
    attempt: &mut Attempt,
    mut prepare: impl FnMut(Option<&native::Helper>, &Path, &mut Attempt) -> Result<()>,
) -> Result<()> {
    let contents = staged.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    fs::create_dir_all(&macos)?;
    fs::create_dir(&resources)?;
    let host = macos.join(a.executable());
    let mac = &a.macos;
    let rust_host = if a.swift.is_empty() {
        let (name, source) = if products.bins.len() == 1 {
            products
                .bins
                .first_key_value()
                .context("missing Rust host")?
        } else {
            products
                .bins
                .get_key_value(a.executable())
                .context("missing named Rust host")?
        };
        copy_binary(source, &host, expected)?;
        Some((name, source))
    } else {
        prepare(None, &host, attempt)?;
        None
    };
    for (name, path) in &products.bins {
        if rust_host.is_some_and(|(bin, _)| bin == name) {
            continue;
        }
        install_binary(
            a,
            expected,
            path,
            &worker_path(a, &contents, name),
            true,
            attempt,
        )?;
    }
    if let Some(path) = &products.library {
        let name = path.file_name().context("invalid cdylib name")?;
        let frameworks = contents.join("Frameworks");
        fs::create_dir(&frameworks)?;
        install_binary(a, expected, path, &frameworks.join(name), false, attempt)?;
        if mac.library_in_resources {
            install_binary(a, expected, path, &resources.join(name), false, attempt)?;
        }
    }
    for p in &a.resources {
        let target = resources.join(p.file_name().context("resource has no name")?);
        ensure!(
            !target.try_exists()? && p.is_file(),
            "duplicate or invalid resource: {}",
            p.display()
        );
        fs::copy(p, target)?;
    }
    mac.resources(&resources)?;
    mac.install_plist(a, &contents, attempt, |helper, target, attempt| {
        prepare(Some(helper), target, attempt)
    })?;
    attempt.phase("signing");
    mac.sign(staged, true)?;
    attempt.phase("verification");
    check_executable(&host)?;
    image::verify(&host, image::HOST, false)?;
    if let Some((_, source)) = rust_host {
        check_image(source, &host)?;
    }
    verify(staged)?;
    if !a.self_test.is_empty() {
        attempt.phase("self_test");
        attempt.data.self_test_passed = Some(false);
        test(a, staged, &host, attempt)?;
        attempt.data.self_test_passed = Some(true);
        attempt.phase("verification");
    }
    verify(staged)
}

fn relocated(staged: &Path, dest: &Path) -> Result<Hashes> {
    snapshot([staged.to_owned()])?
        .into_iter()
        .map(|(p, h)| Ok((dest.join(p.strip_prefix(staged)?), h)))
        .collect()
}

pub struct Deployment<'a> {
    pub a: &'a Bundle,
    pub products: &'a cargo::Products,
    pub origin: &'a provenance::Origin,
    pub outputs: &'a Hashes,
    pub old: Option<&'a Receipt>,
    pub inputs: &'a Hashes,
    pub opts: &'a Options,
    pub jobs: Option<std::num::NonZeroUsize>,
}

pub fn deploy(
    Deployment {
        a,
        products,
        origin,
        outputs,
        old,
        inputs,
        opts,
        jobs,
    }: Deployment<'_>,
    attempt: &mut Attempt,
    current: impl Fn() -> Result<()>,
    save: impl FnOnce(Hashes) -> Result<()>,
) -> Result<()> {
    let dest = a.destination();
    let previous = if opts.adopt {
        ensure!(
            old.is_none(),
            "already managed; --adopt is only for the first migration"
        );
        verify(&dest)?;
        let info = native::plist(&dest.join("Contents/Info.plist"))?;
        ensure!(
            native::string(&info, "CFBundleIdentifier")? == a.identifier
                && native::string(&info, "CFBundleExecutable")? == a.executable(),
            "refusing to adopt unrelated bundle"
        );
        Some(snapshot([dest.clone()])?)
    } else if !opts.stage && owned(&dest, old)? {
        Some(recorded_files(&dest, old.context("missing prior receipt")?))
    } else {
        None
    };
    let existing = previous.is_some() && !opts.force && !opts.adopt;
    if existing
        && old.is_some_and(|r| {
            r.inputs == *inputs
                && products.paths().all(|p| {
                    r.outputs.contains_key(p) && hash_file(p).ok().as_ref() == r.outputs.get(p)
                })
        })
    {
        let prior = old.context("missing prior receipt")?;
        verify_at(a, prior, &dest)?;
        current()?;
        if prior.evidence.is_none() {
            save(recorded_files(&dest, prior))?;
        }
        attempt.data.outcome = "unchanged".into();
        buildln!("App unchanged: {}", dest.display());
        return Ok(());
    }
    let mut staging = tempfile::Builder::new()
        .prefix("candidate-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(STATE)?;
    let staged = staging.path().join(&dest);
    if existing {
        verify(&dest)?;
    }
    let context = if opts.stage || opts.adopt || opts.force {
        None
    } else {
        retry::context(origin, &previous, outputs)
            .map_err(|error| {
                diagnostic!("Publication retry unavailable: {error:#}");
            })
            .ok()
    };
    let resumed = match context.as_deref() {
        Some(key) => retry::restore(a, &staged, key).unwrap_or_else(|error| {
            diagnostic!("Candidate cannot be reused ({error:#}). Building a new one.");
            None
        }),
        None => None,
    };
    let prepare =
        |helper: Option<&native::Helper>, target: &Path, attempt: &mut Attempt| -> Result<()> {
            let key = helper.map_or_else(|| "<swift-host>".into(), native::Helper::key);
            let stamp = inputs
                .get(Path::new(&key))
                .context("missing Swift fingerprint")?;
            let checkpoint = checkpoint::Checkpoint::new(&a.name, &key);
            let source = dest.join(target.strip_prefix(&staged)?);
            let prior = old.filter(|r| {
                (existing || opts.from_installed.is_some())
                    && r.inputs.get(Path::new(&key)) == Some(stamp)
                    && r.executables.contains(&source)
            });
            let name = if helper.is_some() {
                key.as_str()
            } else {
                "host"
            };
            let fingerprint = format!(
                "{stamp}/{}",
                target
                    .file_name()
                    .context("missing Swift binary name")?
                    .to_string_lossy()
            );
            ensure!(
                opts.from_installed != Some(Installed::All) || prior.is_some(),
                "installed Swift component is unproven: {name}"
            );
            if let Some(old) = prior {
                copy_binary(&source, target, &old.outputs)?;
                let _ = attempt
                    .events
                    .send(progress::Event::Note("swift_reused", name.into()));
                attempt
                    .data
                    .swift_products
                    .insert(key.clone(), "installed".into());
                buildln!("cached: Swift {name}");
                attempt.data.reused += 1;
            } else if !opts.force && checkpoint.restore(&fingerprint, target)? {
                let _ = attempt
                    .events
                    .send(progress::Event::Note("swift_resumed", name.into()));
                attempt
                    .data
                    .swift_products
                    .insert(key.clone(), "checkpoint".into());
                buildln!("resumed: Swift {name}");
                attempt.data.reused += 1;
            } else {
                attempt.phase("swift");
                let _ = attempt
                    .events
                    .send(progress::Event::Note("swift_start", name.into()));
                a.macos.compile(
                    target,
                    helper.map_or(&a.swift, |h| &h.swift),
                    helper,
                    jobs,
                    attempt,
                )?;
                attempt.data.swift_products.insert(key, "built".into());
                attempt.data.built += 1;
                attempt.phase("verification");
                current()?;
                checkpoint.save(&fingerprint, target)?;
            }
            attempt.phase("packaging");
            Ok(())
        };
    let (checked, expected) = if let Some(verified) = resumed {
        attempt.phase("publication_retry");
        attempt.data.publication_resumed = true;
        attempt.data.reused += usize::from(!a.swift.is_empty()) + a.macos.helpers.len();
        ensure!(
            relocated(&staged, &dest)? == verified.1,
            "candidate changed during recovery"
        );
        buildln!("Resuming verified candidate for {}", a.name);
        verified
    } else {
        attempt.phase("packaging");
        let mut sources = outputs.clone();
        if let Some(receipt) = old {
            sources.extend(recorded_files(&dest, receipt));
        }
        assemble(a, products, &sources, &staged, attempt, prepare)?;
        (std::time::SystemTime::now(), relocated(&staged, &dest)?)
    };
    attempt.phase("verification");
    current()?;
    if opts.stage {
        staged::mark(&staged, &expected)?;
        attempt.data.outcome = "staged".into();
        buildln!(
            "Verified candidate (not deployed): {}",
            staging.keep().join(dest).display()
        );
        return Ok(());
    }
    if let Some(key) = &context {
        retry::remember(a, &staged, key, checked, &expected)?;
        staging.disable_cleanup(true);
    }
    attempt.phase("coordination");
    let _locks = a
        .coordination
        .acquire()
        .context(Blocked("app_coordination"))?;
    if let Some(prior) = &previous {
        attempt.phase("waiting_for_app");
        guard::idle(&dest, a).context(Blocked("app_coordination"))?;
        ensure!(
            snapshot([dest.clone()])? == *prior,
            "destination changed during build"
        );
    }
    attempt.phase("publication");
    current()?;
    ensure!(
        relocated(&staged, &dest)? == expected,
        "candidate changed before publication"
    );
    recovery::prepare(a, staging.path(), &previous, &expected)?;
    if let Err(err) = publish_app_bundle(&staged, &dest, previous.is_some(), |path| {
        if let Some(prior) = &previous {
            ensure!(
                relocated(&staged, &dest)? == *prior,
                "old app changed at publication"
            );
        }
        verify(path)?;
        ensure!(
            snapshot([dest.clone()])? == expected,
            "published contents changed"
        );
        current()?;
        save(expected)
    }) {
        return Err(err.context(format!("staging retained at {}", staging.keep().display())));
    }
    if let Err(err) = recovery::finish(a, staging.path()) {
        return Err(err.context(format!(
            "publication needs recovery at {}",
            staging.keep().display()
        )));
    }
    staging.disable_cleanup(false);
    if opts.adopt {
        buildln!(
            "Previous app retained: {}",
            staging.keep().join(&dest).display()
        );
    }
    retry::retire(a);
    attempt.data.outcome = "deployed".into();
    if !a.swift.is_empty() {
        checkpoint::Checkpoint::new(&a.name, "<swift-host>").retire();
    }
    for helper in &a.macos.helpers {
        checkpoint::Checkpoint::new(&a.name, &helper.key()).retire();
    }
    buildln!("Deployed and verified: {}", dest.display());
    Ok(())
}
