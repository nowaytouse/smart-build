//! Declarative macOS build settings. No application-specific names or entry points.
use super::*;
use crate::app::run;
use serde_json::Value;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mac {
    pub plist: Option<PathBuf>,
    pub icon_png: Option<PathBuf>,
    pub version_manifest: Option<PathBuf>,
    pub full_revision: bool,
    pub worker_names: BTreeMap<String, String>,
    pub resource_map: BTreeMap<PathBuf, PathBuf>,
    pub entitlements: Option<PathBuf>,
    pub signing_identity: Option<String>,
    pub minimum_system: Option<String>,
    pub revision_key: Option<String>,
    pub cargo_version: bool,
    pub swift_version: Option<String>,
    pub frameworks: Vec<String>,
    pub workers_in_resources: bool,
    pub library_in_resources: bool,
    pub resource_dirs: Vec<PathBuf>,
    pub require_localized_info: bool,
    pub catalogs: BTreeMap<String, PathBuf>,
    pub helpers: Vec<Helper>,
    pub test_identifier: Option<String>,
    pub test_state_env: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Helper {
    pub name: String,
    pub plist: PathBuf,
    pub swift: Vec<PathBuf>,
    #[serde(default)]
    pub frameworks: Vec<String>,
    #[serde(default)]
    pub inherit_branding: bool,
    #[serde(default)]
    pub parse_as_library: bool,
    #[serde(default)]
    pub warnings_as_errors: bool,
    #[serde(default)]
    pub self_test: Vec<String>,
}

impl Helper {
    pub fn key(&self) -> String {
        format!("<swift-helper:{}>", self.name)
    }
}

pub fn plist(path: &Path) -> Result<Value> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "--"])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "cannot read plist {}",
        path.display()
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub fn string<'a>(info: &'a Value, key: &str) -> Result<&'a str> {
    info[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key} in plist"))
}

fn replace(path: &Path, key: &str, value: &str) -> Result<()> {
    run(Command::new("/usr/bin/plutil")
        .args(["-replace", key, "-string", value, "--"])
        .arg(path))
}

fn revision(full: bool) -> Result<String> {
    if !Path::new(".git").try_exists()? {
        return Ok("unknown".into());
    }
    let out = Command::new("git")
        .args([
            "rev-parse",
            if full { "--verify" } else { "--short=12" },
            "HEAD",
        ])
        .output()?;
    ensure!(out.status.success(), "cannot determine Git revision");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn version(manifest: &Path) -> Result<String> {
    let m = fs::read_to_string(manifest)?.parse::<toml::Table>()?;
    let from = |p: &toml::Value| p.get("version")?.as_str().map(str::to_owned);
    m.get("package")
        .and_then(from)
        .or_else(|| m.get("workspace")?.get("package").and_then(from))
        .context("missing Cargo package or workspace version")
}

impl Mac {
    pub fn paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = self
            .plist
            .iter()
            .chain(&self.entitlements)
            .chain(&self.icon_png)
            .chain(&self.version_manifest)
            .chain(self.resource_map.values())
            .chain(&self.resource_dirs)
            .chain(self.catalogs.values())
            .cloned()
            .collect();
        for h in &self.helpers {
            paths.push(h.plist.clone());
            paths.extend_from_slice(&h.swift);
        }
        if self.cargo_version {
            paths.push("Cargo.toml".into());
        }
        paths
    }

    pub fn validate(&self, a: &Bundle, cfg: &Recipe) -> Result<()> {
        ensure!(
            cfg.cdylib.is_some() || !self.library_in_resources,
            "library_in_resources requires cdylib"
        );
        ensure!(
            self.plist.is_some()
                || !(self.cargo_version
                    || self.revision_key.is_some()
                    || self.minimum_system.is_some()),
            "stamping requires a plist template"
        );
        ensure!(
            !self.full_revision || self.revision_key.is_some(),
            "full_revision needs revision_key"
        );
        ensure!(
            self.plist.is_some() || (self.icon_png.is_none() && self.version_manifest.is_none()),
            "icon and version check need a plist"
        );
        for key in self.resource_map.keys() {
            relative(key)?;
        }
        for (bin, name) in &self.worker_names {
            ensure!(
                cfg.bins.contains(bin)
                    && (!a.swift.is_empty() || (cfg.bins.len() > 1 && bin != a.executable())),
                "not a worker: {bin}"
            );
            component(name)?;
        }
        for p in self.paths() {
            relative(&p)?;
        }
        for d in &self.resource_dirs {
            ensure!(d.is_dir(), "missing resource directory: {}", d.display());
        }
        for locale in self.catalogs.keys() {
            component(locale)?;
        }
        for h in &self.helpers {
            component(&h.name)?;
            ensure!(
                h.self_test.is_empty() || !a.self_test.is_empty(),
                "helper tests require a host self-test"
            );
            ensure!(!h.swift.is_empty(), "helper requires Swift sources");
            for p in &h.swift {
                ensure!(
                    p.is_file() && p.extension().is_some_and(|e| e == "swift"),
                    "invalid helper source: {}",
                    p.display()
                );
            }
        }
        if let Some(id) = &self.test_identifier {
            component(id)?;
            ensure!(
                id != &a.identifier && !a.self_test.is_empty(),
                "test identity must differ from the app and have test arguments"
            );
        }
        for key in &self.test_state_env {
            ensure!(
                !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                "invalid test environment key"
            );
        }
        self.minimum()?;
        Ok(())
    }

    pub fn minimum(&self) -> Result<Option<String>> {
        let Some(default) = &self.minimum_system else {
            return Ok(None);
        };
        let value = std::env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| default.clone());
        ensure!(
            value.split('.').all(|s| s.parse::<u16>().is_ok()),
            "invalid macOS deployment target"
        );
        Ok(Some(value))
    }

    fn identity(&self) -> Result<String> {
        let Some(default) = &self.signing_identity else {
            return Ok("-".into());
        };
        let identity = match std::env::var("CODESIGN_IDENTITY") {
            Ok(id) if !id.trim().is_empty() => id.trim().to_owned(),
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("invalid CODESIGN_IDENTITY"),
            _ => default.trim().to_owned(),
        };
        ensure!(!identity.is_empty(), "empty signing identity");
        Ok(identity)
    }

    pub fn stamp_inputs(&self, app: &Bundle, hashes: &mut Hashes) -> Result<()> {
        let mut stamp = |key: &str, sources: &[PathBuf], helper: Option<&Helper>| -> Result<()> {
            let cmd = self.swift_command(sources, helper)?;
            let args: Vec<_> = cmd.get_args().collect();
            let files: Vec<_> = sources
                .iter()
                .map(|p| hashes.get(p).context("missing Swift input"))
                .collect::<Result<_>>()?;
            let env: Vec<_> = hashes
                .iter()
                .filter(|(p, _)| p.to_string_lossy().starts_with("<env:"))
                .collect();
            let toolchain = hashes
                .get(Path::new("<swift-toolchain>"))
                .context("missing Swift toolchain")?;
            let bytes = serde_json::to_vec(&(std::env::consts::ARCH, toolchain, args, files, env))?;
            hashes.insert(key.into(), blake3::hash(&bytes).to_hex().to_string());
            Ok(())
        };
        if !app.swift.is_empty() {
            stamp("<swift-host>", &app.swift, None)?;
        }
        for helper in &self.helpers {
            stamp(&helper.key(), &helper.swift, Some(helper))?;
        }
        if self.revision_key.is_some() {
            hashes.insert("<revision>".into(), revision(self.full_revision)?);
        }
        if let Some(v) = self.minimum()? {
            hashes.insert("<macos-target>".into(), v);
        }
        hashes.insert(
            "<signing>".into(),
            blake3::hash(self.identity()?.as_bytes())
                .to_hex()
                .to_string(),
        );
        Ok(())
    }

    pub fn describe(&self) -> Result<()> {
        let signing = if self.identity()? == "-" {
            "ad hoc"
        } else {
            "named identity"
        };
        reportln!(
            "{} nested apps, {} locales, {signing}",
            self.helpers.len(),
            self.catalogs.len()
        );
        Ok(())
    }

    pub fn sign(&self, path: &Path, entitled: bool) -> Result<()> {
        let mut cmd = Command::new("/usr/bin/codesign");
        cmd.args(["--force", "--sign"]).arg(self.identity()?);
        if entitled && let Some(p) = &self.entitlements {
            cmd.arg("--entitlements").arg(p);
        }
        run(cmd.arg(path))
            .with_context(|| format!("sign {} (no implicit fallback to ad hoc)", path.display()))
    }

    fn swift_command(&self, sources: &[PathBuf], helper: Option<&Helper>) -> Result<Command> {
        let mut cmd = Command::new("/usr/bin/xcrun");
        cmd.args(["swiftc", "-O"]);
        if let Some(version) = &self.swift_version {
            cmd.arg("-swift-version").arg(version);
        }
        if let Some(v) = self.minimum()? {
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                "x86_64" => "x86_64",
                other => anyhow::bail!("unsupported macOS architecture {other}"),
            };
            cmd.arg("-target").arg(format!("{arch}-apple-macos{v}"));
        }
        let frameworks = if let Some(h) = helper {
            if h.parse_as_library {
                cmd.arg("-parse-as-library");
            }
            if h.warnings_as_errors {
                cmd.arg("-warnings-as-errors");
            }
            &h.frameworks
        } else {
            &self.frameworks
        };
        for framework in frameworks {
            cmd.arg("-framework").arg(framework);
        }
        cmd.args(sources.iter().map(|p| Path::new(".").join(p)));
        Ok(cmd)
    }

    pub fn compile(
        &self,
        host: &Path,
        sources: &[PathBuf],
        helper: Option<&Helper>,
        jobs: Option<std::num::NonZeroUsize>,
        attempt: &mut Attempt,
    ) -> Result<()> {
        println!("Compiling Swift: {}", host.display());
        let mut command = self.swift_command(sources, helper)?;
        let (jobs, _slot) = attempt.compiler_jobs(jobs);
        if let Some(jobs) = jobs {
            command.arg("-j").arg(jobs.to_string());
        }
        attempt.child_status(command.arg("-o").arg(host).status()?, "Swift compiler")
    }

    fn stamp(&self, path: &Path) -> Result<()> {
        if self.cargo_version {
            let v = version(Path::new("Cargo.toml"))?;
            for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
                replace(path, key, &v)?;
            }
        }
        if let Some(key) = &self.revision_key {
            replace(path, key, &revision(self.full_revision)?)?;
        }
        if let Some(min) = self.minimum()? {
            replace(path, "LSMinimumSystemVersion", &min)?;
        }
        Ok(())
    }

    pub fn install_plist(
        &self,
        a: &Bundle,
        contents: &Path,
        attempt: &mut Attempt,
        mut prepare: impl FnMut(&Helper, &Path, &mut Attempt) -> Result<()>,
    ) -> Result<()> {
        let dest = contents.join("Info.plist");
        if let Some(template) = &self.plist {
            fs::copy(template, &dest)?;
            self.stamp(&dest)?;
        } else {
            fs::write(
                &dest,
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{0}</string>
<key>CFBundleName</key><string>{2}</string>
<key>CFBundleIdentifier</key><string>{1}</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
                    a.executable(),
                    a.identifier,
                    a.name
                ),
            )?;
        }
        let info = plist(&dest)?;
        ensure!(
            string(&info, "CFBundleIdentifier")? == a.identifier
                && string(&info, "CFBundleExecutable")? == a.executable(),
            "unexpected bundle identity or executable"
        );
        if let Some(manifest) = &self.version_manifest {
            ensure!(
                string(&info, "CFBundleShortVersionString")? == version(manifest)?,
                "bundle version differs from {}",
                manifest.display()
            );
        }
        if let Some(source) = &self.icon_png {
            let icon = string(&info, "CFBundleIconFile")?;
            component(icon)?;
            let stem = icon.strip_suffix(".icns").unwrap_or(icon);
            component(stem)?;
            let path = contents.join("Resources").join(format!("{stem}.icns"));
            ensure!(!path.try_exists()?, "duplicate app icon");
            let scratch = tempfile::tempdir_in(STATE)?;
            let set = scratch.path().join("AppIcon.iconset");
            fs::create_dir(&set)?;
            for size in [16, 32, 128, 256, 512] {
                for scale in [1, 2] {
                    let pixels = (size * scale).to_string();
                    let suffix = if scale == 2 { "@2x" } else { "" };
                    run(Command::new("/usr/bin/sips")
                        .args(["-z", &pixels, &pixels])
                        .arg(Path::new(".").join(source))
                        .arg("--out")
                        .arg(set.join(format!("icon_{size}x{size}{suffix}.png")))
                        .stdout(Stdio::null()))?;
                }
            }
            run(Command::new("/usr/bin/iconutil")
                .args(["-c", "icns", "-o"])
                .arg(&path)
                .arg(&set))?;
            ensure!(path.metadata()?.len() > 0, "empty generated icon");
        }
        if let Some(path) = &self.entitlements {
            run(Command::new("/usr/bin/plutil")
                .args(["-lint", "--"])
                .arg(path))?;
        }
        let mut ids = std::collections::HashSet::from([a.identifier.clone()]);
        for h in &self.helpers {
            let bundle = contents.join("Helpers").join(format!("{}.app", h.name));
            let inner = bundle.join("Contents");
            fs::create_dir_all(&inner)?;
            fs::create_dir(inner.join("MacOS"))?;
            let helper_info = inner.join("Info.plist");
            fs::copy(&h.plist, &helper_info)?;
            let helper = plist(&helper_info)?;
            ensure!(
                ids.insert(string(&helper, "CFBundleIdentifier")?.to_owned()),
                "duplicate bundle identifier"
            );
            let exe = string(&helper, "CFBundleExecutable")?;
            component(exe)?;
            self.stamp(&helper_info)?;
            if h.inherit_branding {
                let name = string(&info, "CFBundleName")?;
                let icon = string(&info, "CFBundleIconFile")?;
                component(icon)?;
                let mut file = PathBuf::from(icon);
                if file.extension().is_none() {
                    file.set_extension("icns");
                }
                fs::create_dir(inner.join("Resources"))?;
                fs::copy(
                    contents.join("Resources").join(&file),
                    inner.join("Resources").join(&file),
                )?;
                for (k, v) in [
                    ("CFBundleName", name),
                    (
                        "CFBundleDisplayName",
                        info["CFBundleDisplayName"].as_str().unwrap_or(name),
                    ),
                    ("CFBundleIconFile", icon),
                ] {
                    replace(&helper_info, k, v)?;
                }
            }
            let executable = inner.join("MacOS").join(exe);
            prepare(h, &executable, attempt)?;
            image::verify(&executable, image::HOST, false)?;
            attempt.phase("signing");
            self.sign(&bundle, false)?;
            attempt.phase("verification");
            app::verify(&bundle)?;
            attempt.phase("packaging");
        }
        Ok(())
    }

    pub fn resources(&self, root: &Path) -> Result<()> {
        let mapped = self
            .resource_map
            .iter()
            .map(|(dest, src)| (src, root.join(dest)));
        let merged = self.resource_dirs.iter().map(|dir| (dir, root.to_owned()));
        for (dir, destination) in merged.chain(mapped) {
            for entry in WalkDir::new(dir).follow_root_links(false) {
                let entry = entry?;
                let src = entry.path();
                let dest = if entry.depth() == 0 {
                    destination.clone()
                } else {
                    destination.join(src.strip_prefix(dir)?)
                };
                if entry.file_type().is_dir() {
                    fs::create_dir_all(dest)?;
                } else {
                    ensure!(
                        entry.file_type().is_file() && !dest.try_exists()?,
                        "invalid or duplicate resource: {}",
                        src.display()
                    );
                    if entry.depth() == 0 {
                        ensure!(
                            src.metadata()?.len() > 0,
                            "empty required resource: {}",
                            src.display()
                        );
                        fs::create_dir_all(dest.parent().context("resource has no parent")?)?;
                    }
                    fs::copy(src, dest)?;
                }
            }
        }
        let mut keys = None;
        for (locale, source) in &self.catalogs {
            let map: BTreeMap<String, String> = serde_json::from_slice(&fs::read(source)?)?;
            let names: Vec<_> = map.into_keys().collect();
            ensure!(
                !names.is_empty() && keys.as_ref().is_none_or(|k| *k == names),
                "{locale} localization keys differ or are empty"
            );
            keys = Some(names);
            let dir = root.join(format!("{locale}.lproj"));
            fs::create_dir_all(&dir)?;
            let dest = dir.join("Localizable.strings");
            ensure!(!dest.try_exists()?, "duplicate catalog {locale}");
            run(Command::new("/usr/bin/plutil")
                .args(["-convert", "binary1", "-o"])
                .arg(&dest)
                .arg("--")
                .arg(source))?;
            let localized_info = dir.join("InfoPlist.strings");
            if self.require_localized_info || localized_info.try_exists()? {
                ensure!(
                    localized_info.is_file(),
                    "missing {locale} InfoPlist.strings"
                );
                run(Command::new("/usr/bin/plutil")
                    .args(["-lint", "--"])
                    .arg(&localized_info))?;
            }
            run(Command::new("/usr/bin/plutil")
                .args(["-lint", "--"])
                .arg(dest))?;
        }
        Ok(())
    }
}
