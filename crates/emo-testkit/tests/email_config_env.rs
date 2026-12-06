//! Focused environment parsing regression test. This integration-test binary
//! contains one test so process environment mutation cannot race another test.

use std::ffi::{OsStr, OsString};
use std::time::Duration;

use emo_channel_email::config::EmailAccount;
use emo_channel_email::transport::{AuthCredentials, Endpoint};
use emo_channel_email::{
    ENV_ACCOUNTS, ENV_ALLOW_ATTACHMENTS, ENV_ALLOW_BCC, ENV_CONFIRM_TTL, ENV_POLL_MS, EmailChannel,
    EmailConfig,
};
use emo_core::SecretBytes;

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

    fn set_os(&mut self, name: impl Into<String>, value: &OsStr) {
        let name = name.into();
        let previous = std::env::var_os(&name);
        self.0.push((name.clone(), previous));
        // SAFETY: this binary has exactly one test and does not spawn threads
        // that read the environment while these values are installed.
        unsafe { std::env::set_var(name, value) };
    }

    fn remove(&mut self, name: impl Into<String>) {
        let name = name.into();
        let previous = std::env::var_os(&name);
        self.0.push((name.clone(), previous));
        // SAFETY: same single-test constraints as `set`.
        unsafe { std::env::remove_var(name) };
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
fn email_environment_validation_is_fail_closed() {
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

    env.set(format!("{prefix}_WATCH_FOLDERS"), "InBoX,Archive,archive");
    let config = EmailConfig::from_env().unwrap().unwrap();
    assert_eq!(
        config.accounts[0].watched_folders,
        vec!["INBOX", "Archive", "archive"]
    );
    for duplicate in ["INBOX,inbox", "InBoX,INBOX"] {
        env.set(format!("{prefix}_WATCH_FOLDERS"), duplicate);
        assert!(EmailConfig::from_env().is_err(), "{duplicate:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        env.set_os(
            format!("{prefix}_WATCH_FOLDERS"),
            OsStr::from_bytes(b"INBOX,\xff"),
        );
        assert!(EmailConfig::from_env().is_err());
    }
    env.remove(format!("{prefix}_WATCH_FOLDERS"));
    assert_eq!(
        EmailConfig::from_env().unwrap().unwrap().accounts[0].watched_folders,
        vec!["INBOX"]
    );

    for invalid in ["", "   "] {
        env.set(ENV_ACCOUNTS, invalid);
        assert!(EmailConfig::from_env().unwrap().is_none());
    }
    for invalid in [",", ",,", " , , "] {
        env.set(ENV_ACCOUNTS, invalid);
        assert!(EmailConfig::from_env().is_err(), "{invalid:?}");
    }
    env.set(ENV_ACCOUNTS, &account);

    env.set(format!("{prefix}_CREDENTIAL"), "");
    assert!(EmailConfig::from_env().is_err());
    env.set(format!("{prefix}_CREDENTIAL"), " \t ");
    assert!(EmailConfig::from_env().is_err());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        env.set_os(
            format!("{prefix}_CREDENTIAL"),
            OsStr::from_bytes(b"\xffcredential-canary"),
        );
        assert!(EmailConfig::from_env().is_err());
    }
    env.set(format!("{prefix}_CREDENTIAL"), "test-token");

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

    for (left, right) in [("a-b", "a_b"), ("a.b", "a_b"), ("foo", "FOO")] {
        env.set(ENV_ACCOUNTS, &format!("{left},{right}"));
        let error = EmailConfig::from_env().unwrap_err();
        assert!(
            error.to_string().contains("colliding environment prefixes"),
            "expected collision for {left}/{right}"
        );
    }

    let oauth_account = EmailAccount {
        account_id: "startup".into(),
        imap: Endpoint {
            host: "imap.example.test".into(),
            port: 993,
            implicit_tls: true,
        },
        smtp: Endpoint {
            host: "smtp.example.test".into(),
            port: 465,
            implicit_tls: true,
        },
        credentials: AuthCredentials::OAuth2(SecretBytes::from_text("fixture-token")),
        from: "owner@example.test".into(),
        watched_folders: vec!["INBOX".into()],
        default_identity: false,
        external_recipients: Default::default(),
    };
    let oauth_config = EmailConfig {
        accounts: vec![oauth_account.clone()],
        ..EmailConfig::default()
    };
    env.remove("EMO_EMAIL_IMAP_USERNAME");
    env.set("EMO_EMAIL_SMTP_USERNAME", "owner@example.test");
    let error = EmailChannel::new(oauth_config.clone())
        .err()
        .expect("missing IMAP username must fail startup");
    assert!(error.to_string().contains("IMAP username is required"));

    env.set("EMO_EMAIL_IMAP_USERNAME", "owner@example.test");
    env.remove("EMO_EMAIL_SMTP_USERNAME");
    let error = EmailChannel::new(oauth_config.clone())
        .err()
        .expect("missing SMTP username must fail startup");
    assert!(error.to_string().contains("SMTP username is required"));

    env.set("EMO_EMAIL_SMTP_USERNAME", "owner@example.test");
    env.set(
        "EMO_EMAIL_OAUTH_TOKEN_URL",
        "http://private:secret@oauth.example.test/token",
    );
    let error = EmailChannel::new(oauth_config.clone())
        .err()
        .expect("invalid selected OAuth settings must fail startup");
    assert!(error.to_string().contains("HTTPS"));
    assert!(!error.to_string().contains("secret"));

    env.set(
        "EMO_EMAIL_OAUTH_TOKEN_URL",
        "https://oauth.example.test/token",
    );
    env.remove("EMO_EMAIL_OAUTH_CLIENT_ID");
    assert!(EmailChannel::new(oauth_config.clone()).is_err());
    env.set("EMO_EMAIL_OAUTH_CLIENT_ID", "");
    assert!(EmailChannel::new(oauth_config.clone()).is_err());
    env.set("EMO_EMAIL_OAUTH_CLIENT_ID", "   ");
    assert!(EmailChannel::new(oauth_config.clone()).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        env.set_os(
            "EMO_EMAIL_OAUTH_CLIENT_ID",
            OsStr::from_bytes(b"\xffclient-id-canary"),
        );
        assert!(EmailChannel::new(oauth_config.clone()).is_err());
    }
    env.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id");
    env.set("EMO_EMAIL_OAUTH_CLIENT_SECRET", "");
    assert!(EmailChannel::new(oauth_config.clone()).is_err());
    env.set("EMO_EMAIL_OAUTH_CLIENT_SECRET", "   ");
    assert!(EmailChannel::new(oauth_config.clone()).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        env.set_os(
            "EMO_EMAIL_OAUTH_CLIENT_SECRET",
            OsStr::from_bytes(b"\xffclient-secret-canary"),
        );
        assert!(EmailChannel::new(oauth_config.clone()).is_err());
    }
    env.remove("EMO_EMAIL_OAUTH_CLIENT_SECRET");

    let mut app_password_account = oauth_account;
    app_password_account.credentials =
        AuthCredentials::AppPassword(SecretBytes::from_text("fixture-app-password"));
    assert!(
        EmailChannel::new(EmailConfig {
            accounts: vec![app_password_account],
            ..EmailConfig::default()
        })
        .is_ok()
    );
}
