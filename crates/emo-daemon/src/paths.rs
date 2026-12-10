use std::fs;
use std::path::{Path, PathBuf};

use crate::DaemonError;

#[derive(Debug, Clone)]
pub struct EmoHome {
    root: PathBuf,
}

impl EmoHome {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn resolve(override_path: Option<PathBuf>) -> Self {
        if let Some(path) = override_path {
            return Self::new(path);
        }
        if let Ok(env_home) = std::env::var("EMO_HOME")
            && !env_home.trim().is_empty()
        {
            return Self::new(PathBuf::from(env_home));
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(home.join(".emo"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.run_dir().join("daemon.lock")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.run_dir().join("emo.sock")
    }

    pub fn token_path(&self) -> PathBuf {
        self.run_dir().join("daemon.token")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.run_dir().join("daemon.pid")
    }

    pub fn secrets_dir(&self) -> PathBuf {
        self.root.join("secrets")
    }

    pub fn facts_db_path(&self) -> PathBuf {
        self.root.join("facts.db")
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.root.join("plugins")
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub fn ensure_private_dirs(&self) -> Result<(), DaemonError> {
        ensure_dir_0700(&self.root)?;
        ensure_dir_0700(&self.run_dir())?;
        ensure_dir_0700(&self.secrets_dir())?;
        ensure_dir_0700(&self.plugins_dir())?;
        ensure_dir_0700(&self.bin_dir())?;
        Ok(())
    }
}

pub fn ensure_dir_0700(path: &Path) -> Result<(), DaemonError> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn write_private_file_atomic(path: &Path, content: &[u8]) -> Result<(), DaemonError> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent"))?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp_path, content)?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}
