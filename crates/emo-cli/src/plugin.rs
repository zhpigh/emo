//! Plugin state mutations that require the resident daemon to be stopped.
//!
//! The daemon takes the same exclusive home lock before it discovers enabled
//! plugins. Holding that lock across a mutation is what keeps a concurrent
//! daemon start from observing a half-applied plugin state.

use emo_daemon::EmoPaths;
use fs2::FileExt;

/// Take the exclusive home lock, failing when the resident daemon owns it.
///
/// The returned file must stay alive for the whole mutation.
pub fn require_stopped_daemon(paths: &EmoPaths) -> anyhow::Result<std::fs::File> {
    paths.prepare()?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.lock())?;
    lock.try_lock_exclusive().map_err(|_| {
        anyhow::anyhow!("stop emo-daemon before enabling, disabling, or removing plugins")
    })?;
    Ok(lock)
}
