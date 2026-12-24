//! One pre-signing image per Swift component while a publication is pending.
use super::*;

#[derive(Serialize, Deserialize)]
struct Proof {
    input: String,
    output: String,
}

pub(super) struct Checkpoint(PathBuf);

impl Checkpoint {
    pub fn new(app: &str, key: &str) -> Self {
        let id = blake3::hash(format!("{app}/{key}").as_bytes());
        Self(Path::new(STATE).join(format!("swift-{id}")))
    }

    fn proof(&self) -> PathBuf {
        self.0.with_extension("json")
    }

    pub fn restore(&self, stamp: &str, target: &Path) -> Result<bool> {
        let proof = self.proof();
        if !self.0.try_exists()? {
            return Ok(false);
        }
        ensure!(
            self.0.symlink_metadata()?.is_file(),
            "invalid Swift checkpoint"
        );
        let Some(file) = state_file(&proof)? else {
            return Ok(false);
        };
        let Ok(saved) = serde_json::from_reader::<_, Proof>(BufReader::new(file)) else {
            return Ok(false);
        };
        if stamp != saved.input || hash_file(&self.0)? != saved.output {
            return Ok(false);
        }
        fs::copy(&self.0, target)?;
        ensure!(
            hash_file(target)? == saved.output,
            "Swift checkpoint changed while copying"
        );
        check_executable(target)?;
        image::verify(target, image::HOST, false)?;
        Ok(true)
    }

    pub fn save(&self, stamp: &str, source: &Path) -> Result<()> {
        check_executable(source)?;
        image::verify(source, image::HOST, false)?;
        let proof = Proof {
            input: stamp.into(),
            output: hash_file(source)?,
        };
        let tmp = tempfile::NamedTempFile::new_in(STATE)?;
        fs::copy(source, tmp.path())?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.0)?;
        persist(&self.proof(), &proof)
    }

    pub fn retire(&self) {
        for path in [self.proof(), self.0.clone()] {
            if let Err(e) = fs::remove_file(path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                diagnostic!("Warning: could not retire Swift checkpoint: {e}");
            }
        }
    }
}
