use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoPaths {
    pub root: PathBuf,
}

impl EmoPaths {
    pub fn discover() -> Self {
        if let Some(value) = std::env::var_os("EMO_HOME") {
            return Self {
                root: PathBuf::from(value),
            };
        }
        let base = dirs::data_local_dir().unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("share")
        });
        Self {
            root: base.join("emo"),
        }
    }

    pub fn from_home(home: impl Into<PathBuf>) -> Self {
        Self { root: home.into() }
    }

    pub fn socket(&self) -> PathBuf {
        self.run_dir().join("emo.sock")
    }

    pub fn token(&self) -> PathBuf {
        self.run_dir().join("capability")
    }

    pub fn webhook_socket(&self) -> PathBuf {
        self.run_dir().join("webhook.sock")
    }

    pub fn lock(&self) -> PathBuf {
        self.run_dir().join("daemon.lock")
    }

    pub fn database(&self) -> PathBuf {
        self.root.join("facts.db")
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn prepare(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(self.run_dir())?;
        set_private_permissions(&self.root)?;
        set_private_permissions(&self.run_dir())
    }
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_file_private_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub fn set_file_private_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Make a directory owner-only (`0700`).
///
/// A directory that holds collaboration credentials must not be listable or
/// traversable by another local user.
#[cfg(unix)]
pub fn set_private_dir_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
pub fn set_private_dir_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_under_one_home() {
        let temp = tempfile::tempdir().unwrap();
        let paths = EmoPaths::from_home(temp.path());
        assert!(paths.socket().starts_with(temp.path()));
        assert!(paths.database().starts_with(temp.path()));
        assert!(paths.token().starts_with(temp.path()));
        assert!(paths.webhook_socket().starts_with(temp.path()));
    }
}
