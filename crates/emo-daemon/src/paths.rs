use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::DaemonError;

/// Metadata written atomically to `$EMO_HOME/run/daemon.meta` (`0600`) on startup.
/// All fields carry `#[serde(default)]` so older or partial metadata files deserialize cleanly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonMeta {
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_sha256: Option<String>,
    #[serde(default)]
    pub started_at_ms: i64,
}

/// Compute lowercase hex SHA-256 of an on-disk file in bounded chunks.
pub fn compute_file_sha256(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// Compute lowercase hex SHA-256 of the currently running executable.
pub fn current_exe_sha256() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    compute_file_sha256(&exe)
}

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
            .or_else(|| std::env::var_os("USERPROFILE"))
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

    /// Deterministic local Windows named-pipe path scoped to this `$EMO_HOME`.
    /// Stored inside `$EMO_HOME/run/emo.sock` on Windows so daemon readiness
    /// checks and cleanup follow the same lifecycle as Unix-domain sockets.
    pub fn windows_pipe_name(&self) -> String {
        windows_pipe_name_for_root(&self.root)
    }

    pub fn token_path(&self) -> PathBuf {
        self.run_dir().join("daemon.token")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.run_dir().join("daemon.pid")
    }

    pub fn meta_path(&self) -> PathBuf {
        self.run_dir().join("daemon.meta")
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
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Computes a deterministic local Windows named pipe path (`\\.\pipe\emo-<16hex>`)
/// scoped to `root` without exposing filesystem paths in the pipe name.
pub fn windows_pipe_name_for_root(root: &Path) -> String {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!(r"\\.\pipe\emo-{}", &digest[..16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_pipe_name_is_deterministic_and_local_only() {
        let p = Path::new("/tmp/emo-test-home");
        let a = windows_pipe_name_for_root(p);
        let b = windows_pipe_name_for_root(p);
        assert_eq!(a, b);
        assert!(a.starts_with(r"\\.\pipe\emo-"));
        assert_eq!(a.len(), r"\\.\pipe\emo-".len() + 16);
    }
}
