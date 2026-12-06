//! `emo` command-line client library.
//!
//! The binary is a thin wrapper; the onboarding planner lives here so tests can
//! exercise detection, transactional config writes, and store verification
//! without spawning a subprocess.

pub mod plugin;
pub mod setup;
