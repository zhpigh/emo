//! Focused environment parsing regression test. This integration-test binary
//! contains one test so process environment mutation cannot race another test.

use std::ffi::OsString;
use std::time::Duration;

use emo_channel_email::{
    ENV_ACCOUNTS, ENV_ALLOW_ATTACHMENTS, ENV_ALLOW_BCC, ENV_CONFIRM_TTL, ENV_POLL_MS, EmailConfig,
};

struct EnvGuard(Vec<(String, Option<OsString>)>);

impl EnvGuard {
    fn set(&mut self, name: impl Into<String>, value: &str) {
        let name = name.into();
        let previous = std::env::var_os(&name);
        self.0.push((name.clone(), previous));
        // SAFETY: this binary has exactly one test and does not spawn threads
        // that read the environment while these values are installed.
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, previous) in self.0.drain(..).rev() {
            match previous {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

#[test]
fn confirm_ttl_is_seconds_and_poll_interval_is_milliseconds() {
    let account = format!("envtest{}", std::process::id());
    let prefix = format!("EMO_EMAIL_ACCOUNT_{}", account.to_ascii_uppercase());
    let mut env = EnvGuard(Vec::new());
    env.set(ENV_ACCOUNTS, &account);
    env.set(ENV_ALLOW_ATTACHMENTS, "0");
    env.set(ENV_ALLOW_BCC, "0");
    env.set(ENV_CONFIRM_TTL, "2");
    env.set(ENV_POLL_MS, "250");
    for (suffix, value) in [
        ("IMAP_HOST", "imap.test"),
        ("SMTP_HOST", "smtp.test"),
        ("AUTH_MODE", "oauth2"),
        ("CREDENTIAL", "test-token"),
        ("FROM", "owner@example.test"),
        ("DEFAULT_IDENTITY", "1"),
    ] {
        let name = format!("{prefix}_{suffix}");
        env.set(name, value);
    }

    let config = EmailConfig::from_env().unwrap().unwrap();
    assert_eq!(config.confirmation_ttl, Duration::from_secs(2));
    assert_eq!(config.poll_interval, Duration::from_millis(250));
    assert_eq!(config.accounts.len(), 1);
    assert!(config.accounts[0].default_identity);
    assert_eq!(
        config.resolve_identity(None).unwrap().from,
        "owner@example.test"
    );

    env.set(ENV_POLL_MS, "300000");
    let config = EmailConfig::from_env().unwrap().unwrap();
    assert_eq!(config.poll_interval, Duration::from_secs(300));

    for invalid in ["0", "301", "not-a-number"] {
        env.set(ENV_CONFIRM_TTL, invalid);
        assert!(EmailConfig::from_env().is_err());
    }
    env.set(ENV_CONFIRM_TTL, "300");
    assert_eq!(
        EmailConfig::from_env().unwrap().unwrap().confirmation_ttl,
        Duration::from_secs(300)
    );

    let colliding = format!("{account}-a,{account}_a");
    env.set(format!("{prefix}_DEFAULT_IDENTITY"), "0");
    env.set(ENV_ACCOUNTS, &colliding);
    let error = EmailConfig::from_env().unwrap_err();
    assert!(error.to_string().contains("colliding environment prefixes"));
}
