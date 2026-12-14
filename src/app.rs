use super::*;
use crate::{publish::publish_app_bundle, uuid::macho_image_ids};

fn run(cmd: &mut Command) -> Result<()> {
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

fn sign(path: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(path))
}

fn idle(path: &Path) -> Result<()> {
    let root = path.canonicalize()?;
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: null requests the count. Both subsequent buffers are sized in bytes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    ensure!(count > 0, "could not enumerate processes");
    let mut pids = vec![0i32; count as usize + 256];
    let size = std::mem::size_of_val(pids.as_slice()).try_into()?;
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    ensure!(
        n > 0 && (n as usize) < pids.len(),
        "incomplete process list"
    );
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    for &pid in &pids[..n as usize] {
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            continue;
        }
        let exe = Path::new(std::ffi::OsStr::from_bytes(&buf[..len as usize]));
        ensure!(
            !exe.starts_with(&root) && !exe.canonicalize().is_ok_and(|p| p.starts_with(&root)),
            "app or helper running; deployment deferred"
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

pub fn verify_managed(a: &Bundle, old: &Receipt) -> Result<()> {
    let path = PathBuf::from(format!("{}.app", a.name));
    ensure!(owned(&path, Some(old))?, "managed app missing");
    verify(&path)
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

pub fn deploy(
    a: &Bundle,
    artifacts: &BTreeMap<String, PathBuf>,
    old: Option<&Receipt>,
    inputs: &Hashes,
    force: bool,
    current: impl Fn() -> Result<()>,
    save: impl FnOnce(Hashes) -> Result<()>,
) -> Result<()> {
    let dest = PathBuf::from(format!("{}.app", a.name));
    let exists = owned(&dest, old)?;
    if exists
        && !force
        && old.is_some_and(|r| {
            r.inputs == *inputs
                && artifacts.values().all(|p| {
                    r.outputs.contains_key(p) && hash_file(p).ok().as_ref() == r.outputs.get(p)
                })
        })
    {
        verify(&dest)?;
        println!("App unchanged: {}", dest.display());
        return current();
    }
    let staging = tempfile::Builder::new()
        .prefix(".smart-build-")
        .tempdir_in(STATE)?;
    let staged = staging.path().join(&dest);
    let contents = staged.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    fs::create_dir_all(&macos)?;
    fs::create_dir(&resources)?;
    let host = macos.join(&a.name);
    if a.swift.is_empty() {
        fs::copy(
            artifacts.values().next().context("missing Rust host")?,
            &host,
        )?;
    } else {
        let reusable = exists
            && !force
            && old.is_some_and(|r| {
                // Only reuse a signed host when every changed input is Rust source.
                inputs.keys().chain(r.inputs.keys()).all(|p| {
                    p.extension().is_some_and(|ext| ext == "rs") || inputs.get(p) == r.inputs.get(p)
                })
            });
        if reusable {
            verify(&dest)?;
            fs::copy(dest.join("Contents/MacOS").join(&a.name), &host)?;
            println!("cached: Swift host");
        } else {
            run(Command::new("/usr/bin/xcrun")
                .args(["swiftc", "-O"])
                .args(a.swift.iter().map(|p| Path::new(".").join(p)))
                .arg("-o")
                .arg(&host))?;
        }
        for (name, path) in artifacts {
            relative(Path::new(name))?;
            let target = macos.join(name);
            ensure!(!target.try_exists()?, "helper conflicts with host: {name}");
            fs::copy(path, &target)?;
            sign(&target)?;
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
    fs::write(
        contents.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{0}</string>
<key>CFBundleName</key><string>{0}</string>
<key>CFBundleIdentifier</key><string>{1}</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
            a.name, a.identifier
        ),
    )?;
    sign(&staged)?;
    verify(&staged)?;
    if !a.self_test.is_empty() {
        let mut child = Command::new(&host).args(&a.self_test).spawn()?;
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "self-test failed: {status}");
                break;
            }
            if start.elapsed().as_secs() >= 60 {
                let _ = child.kill();
                child.wait()?;
                anyhow::bail!("candidate self-test exceeded 60 seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        verify(&staged)?;
    }
    let expected: Hashes = snapshot([staged.clone()])?
        .into_iter()
        .map(|(p, h)| (dest.join(p.strip_prefix(&staged).unwrap()), h))
        .collect();
    current()?;
    ensure!(
        owned(&dest, old)? == exists,
        "destination changed during build"
    );
    if exists {
        idle(&dest)?;
    }
    if let Err(err) = publish_app_bundle(&staged, &dest, exists, |path| {
        if exists {
            let prior = old.context("missing prior receipt")?;
            let saved: Hashes = snapshot([staged.clone()])?
                .into_iter()
                .map(|(p, h)| (dest.join(p.strip_prefix(&staged).unwrap()), h))
                .collect();
            ensure!(
                saved == recorded_files(&dest, prior),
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
    println!("Deployed and verified: {}", dest.display());
    Ok(())
}
