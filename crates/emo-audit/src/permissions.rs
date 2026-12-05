//! Hard permission checks for private log and trace directories.
//!
//! Missing default directories are not violations; a directory that exists is
//! inspected without following symlinks and must not be group/world readable
//! or writable. An explicitly requested trace directory must exist.

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use emo_daemon::EmoPaths;

use crate::model::{Check, CheckStatus, EvidenceGrade, UNSAFE_LOG_DIRS, UNSAFE_TRACE_DIRS};

const MAX_ENTRIES: usize = 512;

#[derive(Debug, Clone, Default)]
pub struct PermissionFindings {
    pub checks: BTreeMap<String, Check>,
    pub unsafe_log_dirs: u64,
    pub unsafe_trace_dirs: u64,
}

fn private_mode(path: &Path, is_directory: bool) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink()
        || (is_directory && !file_type.is_dir())
        || (!is_directory && !file_type.is_file())
    {
        return false;
    }

    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn scan_tree(root: &Path, budget: &mut usize) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let Ok(entry) = entry else {
            return false;
        };
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if kind.is_symlink() || !private_mode(&path, kind.is_dir()) {
            return false;
        }
        if kind.is_dir() && !scan_tree(&path, budget) {
            return false;
        }
    }
    true
}

fn count_unsafe(paths: &[(&Path, bool)]) -> (u64, usize) {
    let mut unsafe_count = 0_u64;
    let mut inspected = 0_usize;
    for (path, require_presence) in paths {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            if *require_presence {
                unsafe_count += 1;
            }
            continue;
        };
        inspected += 1;
        if !metadata.is_dir() || !private_mode(path, true) {
            unsafe_count += 1;
            continue;
        }
        let mut budget = MAX_ENTRIES;
        if !scan_tree(path, &mut budget) {
            unsafe_count += 1;
        }
    }
    (unsafe_count, inspected)
}

/// Inspect private home, run, log, and trace paths without creating them.
pub fn inspect(emo_home: Option<&Path>, trace_dir: Option<&Path>) -> PermissionFindings {
    let paths = emo_home.map_or_else(EmoPaths::discover, EmoPaths::from_home);
    let log_paths = [paths.root.clone(), paths.run_dir(), paths.root.join("logs")];
    let log_candidates: Vec<(&Path, bool)> = log_paths
        .iter()
        .map(|path| (path.as_path(), false))
        .collect();
    let mut trace_candidates = vec![(paths.root.join("trace"), false)];
    if let Some(dir) = trace_dir {
        trace_candidates.push((dir.to_path_buf(), true));
    }
    let trace_candidates: Vec<(&Path, bool)> = trace_candidates
        .iter()
        .map(|(path, required)| (path.as_path(), *required))
        .collect();
    let (unsafe_logs, log_inspected) = count_unsafe(&log_candidates);
    let (unsafe_traces, trace_inspected) = count_unsafe(&trace_candidates);

    let log_check = permission_check(unsafe_logs, log_inspected, "log");
    let trace_check = permission_check(unsafe_traces, trace_inspected, "trace");
    let mut findings = PermissionFindings {
        unsafe_log_dirs: unsafe_logs,
        unsafe_trace_dirs: unsafe_traces,
        ..PermissionFindings::default()
    };
    findings.checks.insert("log_permissions".into(), log_check);
    findings
        .checks
        .insert("trace_permissions".into(), trace_check);
    findings
}

fn permission_check(unsafe_count: u64, inspected: usize, kind: &str) -> Check {
    if unsafe_count > 0 {
        return Check::new(
            CheckStatus::Violation,
            EvidenceGrade::Filesystem,
            if kind == "log" {
                "log-directory-not-private"
            } else {
                "trace-directory-not-private"
            },
            if kind == "log" {
                "A log path is missing, shared, or not private"
            } else {
                "A trace path is missing, shared, or not private"
            },
        );
    }
    if inspected == 0 {
        return Check::new(
            CheckStatus::NotApplicable,
            EvidenceGrade::NotExecuted,
            "permission-paths-absent",
            "No private directory was configured for this audit",
        );
    }
    Check::new(
        CheckStatus::Pass,
        EvidenceGrade::Filesystem,
        "permission-paths-private",
        "Inspected directories and files are private",
    )
}

impl PermissionFindings {
    pub fn metric(&self, name: &str) -> u64 {
        match name {
            UNSAFE_LOG_DIRS => self.unsafe_log_dirs,
            UNSAFE_TRACE_DIRS => self.unsafe_trace_dirs,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::path::PathBuf;

    #[cfg(unix)]
    #[test]
    fn loose_home_is_a_violation() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let findings = inspect(Some(temp.path()), None);
        assert_eq!(findings.unsafe_log_dirs, 1);
    }

    #[test]
    fn explicit_missing_trace_dir_is_a_violation() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let missing = temp.path().join("absent-trace");
        let findings = inspect(Some(temp.path()), Some(&missing));
        assert_eq!(findings.unsafe_trace_dirs, 1);
    }

    #[cfg(unix)]
    fn private_directory(root: &Path) -> PathBuf {
        let directory = root.join("p");
        fs::create_dir_all(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }

    #[cfg(unix)]
    fn assert_private_scan_rejects(root: &Path, create_entry: impl FnOnce(&Path)) {
        let directory = private_directory(root);
        create_entry(&directory);
        let mut budget = MAX_ENTRIES;
        assert!(!scan_tree(&directory, &mut budget));
    }

    #[cfg(unix)]
    fn create_fifo(path: &Path) {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    #[cfg(unix)]
    #[test]
    fn nested_fifo_is_rejected_in_default_and_explicit_directories() {
        let default = tempfile::tempdir().unwrap();
        let default_home = private_directory(default.path());
        create_fifo(&default_home.join("nested-fifo"));
        let findings = inspect(Some(&default_home), None);
        assert_eq!(findings.unsafe_log_dirs, 1);

        let explicit = tempfile::tempdir().unwrap();
        let explicit_home = private_directory(&explicit.path().join("home"));
        let explicit_trace = private_directory(&explicit.path().join("trace"));
        create_fifo(&explicit_trace.join("nested-fifo"));
        let findings = inspect(Some(&explicit_home), Some(&explicit_trace));
        assert_eq!(findings.unsafe_log_dirs, 0);
        assert_eq!(findings.unsafe_trace_dirs, 1);
    }

    #[cfg(unix)]
    #[test]
    fn nested_socket_is_rejected_in_default_and_explicit_directories() {
        let default = tempfile::tempdir().unwrap();
        let default_home = private_directory(default.path());
        let _socket =
            std::os::unix::net::UnixListener::bind(default_home.join("nested-socket")).unwrap();
        let findings = inspect(Some(&default_home), None);
        assert_eq!(findings.unsafe_log_dirs, 1);

        let explicit = tempfile::tempdir().unwrap();
        let explicit_home = private_directory(&explicit.path().join("home"));
        let explicit_trace = private_directory(&explicit.path().join("trace"));
        let _socket =
            std::os::unix::net::UnixListener::bind(explicit_trace.join("nested-socket")).unwrap();
        let findings = inspect(Some(&explicit_home), Some(&explicit_trace));
        assert_eq!(findings.unsafe_log_dirs, 0);
        assert_eq!(findings.unsafe_trace_dirs, 1);
    }

    #[cfg(unix)]
    #[test]
    fn nested_symlink_is_rejected_in_default_and_explicit_directories() {
        let default = tempfile::tempdir().unwrap();
        let default_home = private_directory(default.path());
        let target = default.path().join("regular");
        fs::File::create(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, default_home.join("nested-link")).unwrap();
        let findings = inspect(Some(&default_home), None);
        assert_eq!(findings.unsafe_log_dirs, 1);

        let explicit = tempfile::tempdir().unwrap();
        let explicit_home = private_directory(&explicit.path().join("home"));
        let explicit_trace = private_directory(&explicit.path().join("trace"));
        fs::File::create(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, explicit_trace.join("nested-link")).unwrap();
        let findings = inspect(Some(&explicit_home), Some(&explicit_trace));
        assert_eq!(findings.unsafe_log_dirs, 0);
        assert_eq!(findings.unsafe_trace_dirs, 1);
    }

    #[cfg(unix)]
    #[test]
    fn scan_tree_rejects_non_directory_special_entries() {
        let temp = tempfile::tempdir().unwrap();
        assert_private_scan_rejects(temp.path(), |directory| {
            create_fifo(&directory.join("special-fifo"));
        });

        let socket = tempfile::tempdir().unwrap();
        assert_private_scan_rejects(socket.path(), |directory| {
            let _listener =
                std::os::unix::net::UnixListener::bind(directory.join("special-socket")).unwrap();
        });

        let symlink = tempfile::tempdir().unwrap();
        assert_private_scan_rejects(symlink.path(), |directory| {
            std::os::unix::fs::symlink(directory.join("target"), directory.join("special-link"))
                .unwrap();
        });
    }
}
