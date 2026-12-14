use super::*;
pub(crate) mod recovery;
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
    println!(
        "{}: signature and {} Mach-O identities verified",
        e.bundle.display(),
        e.images.len()
    );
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

pub fn verify_managed(a: &Bundle, old: &Receipt) -> Result<()> {
    let path = PathBuf::from(format!("{}.app", a.name));
    ensure!(owned(&path, Some(old))?, "managed app missing");
    verify_executables(&path, a, old)?;
    verify(&path)
}

fn verify_executables(path: &Path, a: &Bundle, old: &Receipt) -> Result<()> {
    check_executable(&path.join("Contents/MacOS").join(a.executable()))?;
    for exe in &old.executables {
        if exe.starts_with(path) {
            check_executable(exe)?;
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

fn install_binary(a: &Bundle, src: &Path, dest: &Path, entitled: bool) -> Result<()> {
    ensure!(!dest.try_exists()?, "duplicate binary: {}", dest.display());
    fs::copy(src, dest)?;
    a.macos.sign(dest, entitled)?;
    verify_signature(dest)?;
    check_image(src, dest)
}

fn verify_signature(path: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(path))
}

fn test(a: &Bundle, staged: &Path, host: &Path) -> Result<()> {
    if a.self_test.is_empty() {
        return Ok(());
    }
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
    cmd.args(&a.self_test).env("TMPDIR", &state);
    for key in &a.macos.test_state_env {
        cmd.env(key, &state);
    }
    println!("Running {} self-test", a.name);
    let mut child = cmd.spawn()?;
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "self-test failed: {status}");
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
    staged: &Path,
    reuse: impl Fn(&str, &Path) -> Result<bool>,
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
        fs::copy(source, &host)?;
        Some((name, source))
    } else {
        if !reuse("<swift-host>", &host)? {
            mac.compile(&host, &a.swift, None)?;
        }
        None
    };
    let location = if mac.workers_in_resources {
        &resources
    } else {
        &macos
    };
    for (name, path) in &products.bins {
        if rust_host.is_some_and(|(bin, _)| bin == name) {
            continue;
        }
        let filename = mac.worker_names.get(name).unwrap_or(name);
        install_binary(a, path, &location.join(filename), true)?;
    }
    if let Some(path) = &products.library {
        let name = path.file_name().context("invalid cdylib name")?;
        let frameworks = contents.join("Frameworks");
        fs::create_dir(&frameworks)?;
        install_binary(a, path, &frameworks.join(name), false)?;
        if mac.library_in_resources {
            install_binary(a, path, &resources.join(name), false)?;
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
    mac.install_plist(a, &contents, reuse)?;
    mac.sign(staged, true)?;
    check_executable(&host)?;
    image::verify(&host, image::HOST, false)?;
    if let Some((_, source)) = rust_host {
        check_image(source, &host)?;
    }
    verify(staged)?;
    test(a, staged, &host)?;
    verify(staged)
}

fn relocated(staged: &Path, dest: &Path) -> Result<Hashes> {
    snapshot([staged.to_owned()])?
        .into_iter()
        .map(|(p, h)| Ok((dest.join(p.strip_prefix(staged)?), h)))
        .collect()
}

pub fn deploy(
    a: &Bundle,
    products: &cargo::Products,
    old: Option<&Receipt>,
    inputs: &Hashes,
    opts: &Options,
    current: impl Fn() -> Result<()>,
    save: impl FnOnce(Hashes) -> Result<()>,
) -> Result<()> {
    let dest = PathBuf::from(format!("{}.app", a.name));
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
        verify_executables(&dest, a, old.context("missing prior receipt")?)?;
        verify(&dest)?;
        current()?;
        println!("App unchanged: {}", dest.display());
        return Ok(());
    }
    let staging = tempfile::Builder::new()
        .prefix("candidate-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(STATE)?;
    let staged = staging.path().join(&dest);
    if existing {
        verify(&dest)?;
    }
    let reuse = |key: &str, target: &Path| -> Result<bool> {
        let Some(old) = old.filter(|_| existing) else {
            return Ok(false);
        };
        let Some(hash) = inputs.get(Path::new(key)) else {
            return Ok(false);
        };
        let source = dest.join(target.strip_prefix(&staged)?);
        if old.inputs.get(Path::new(key)) != Some(hash) || !old.executables.contains(&source) {
            return Ok(false);
        }
        fs::copy(&source, target)?;
        ensure!(
            old.outputs.get(&source) == Some(&hash_file(target)?),
            "Swift executable changed during reuse"
        );
        println!(
            "cached: Swift {}",
            if key == "<swift-host>" { "host" } else { key }
        );
        Ok(true)
    };
    assemble(a, products, &staged, reuse)?;
    let expected = relocated(&staged, &dest)?;
    current()?;
    if opts.stage {
        println!(
            "Verified candidate (not deployed): {}",
            staging.keep().join(dest).display()
        );
        return Ok(());
    }
    let _locks = a.coordination.acquire()?;
    if let Some(prior) = &previous {
        guard::idle(&dest, a)?;
        ensure!(
            snapshot([dest.clone()])? == *prior,
            "destination changed during build"
        );
    }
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
    if opts.adopt {
        println!(
            "Previous app retained: {}",
            staging.keep().join(&dest).display()
        );
    }
    println!("Deployed and verified: {}", dest.display());
    Ok(())
}
