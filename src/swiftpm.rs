use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub product: String,
    #[serde(default)]
    pub resources: Vec<PathBuf>,
}

impl Package {
    pub fn validate(&self) -> Result<()> {
        component(&self.product)?;
        ensure!(
            Path::new("Package.swift").is_file(),
            "missing Package.swift"
        );
        for path in &self.resources {
            relative(path)?;
        }
        Ok(())
    }

    pub fn build(
        &self,
        jobs: Option<std::num::NonZeroUsize>,
        attempt: &mut Attempt,
    ) -> Result<Hashes> {
        if let Ok(meta) = Path::new(".build").symlink_metadata() {
            ensure!(meta.is_dir(), "invalid SwiftPM build directory");
        }
        let mut cmd = Command::new("swift");
        cmd.args(["build", "-c", "release", "--product", &self.product]);
        let (jobs, _slot) = attempt.compiler_jobs(jobs);
        if let Some(jobs) = jobs {
            cmd.arg("--jobs").arg(jobs.to_string());
        }
        if Path::new("Package.resolved").is_file() {
            cmd.arg("--disable-automatic-resolution");
        }
        attempt.child_status(cmd.status()?, "Swift package build")?;
        let out = cmd.arg("--show-bin-path").output()?;
        ensure!(
            out.status.success(),
            "SwiftPM did not report its output directory"
        );
        ensure!(
            Path::new(".build").symlink_metadata()?.is_dir(),
            "invalid SwiftPM build directory"
        );
        let dir = PathBuf::from(String::from_utf8(out.stdout)?.trim()).canonicalize()?;
        ensure!(
            dir.starts_with(Path::new(".build").canonicalize()?),
            "unexpected SwiftPM output directory"
        );
        let product = dir.join(format!("{}{}", self.product, std::env::consts::EXE_SUFFIX));
        check_executable(&product)?;
        image::verify(&product, image::HOST, false)?;
        let mut result = snapshot([product.clone()])?;
        for p in &self.resources {
            let path = dir.join(p);
            ensure!(
                path.canonicalize()?.starts_with(&dir),
                "resource outside SwiftPM product directory"
            );
            let files = snapshot([path])?;
            ensure!(
                !files.is_empty(),
                "empty Swift package resource: {}",
                p.display()
            );
            result.extend(files);
        }
        println!("Swift product: {}", product.display());
        Ok(result)
    }
}
