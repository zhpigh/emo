//! `emo whatsapp gateway|doctor`: the owner-operated WhatsApp Cloud surface.
//!
//! Two commands live here, and both are explicitly owner-initiated:
//!
//! - `gateway` starts the **separate** callback process. It is not the daemon
//!   and it never becomes one. The daemon keeps its private Unix socket; this
//!   process owns the loopback TLS edge and forwards untouched requests to it.
//! - `doctor` verifies the owner's configuration end to end and prints
//!   metadata only: no secret value, no phone number, no message body.
//!
//! The command never registers a webhook with Meta, never starts a tunnel,
//! and never touches the public internet on the owner's behalf.

use std::fmt;
use std::path::PathBuf;

use emo_core::EmoError;

/// The environment variable names the owner sets. Values are read only by the
/// process that needs them and are never printed.
pub const ENV_ACCESS_TOKEN: &str = "EMO_WHATSAPP_ACCESS_TOKEN";
pub const ENV_PHONE_NUMBER_ID: &str = "EMO_WHATSAPP_PHONE_NUMBER_ID";
pub const ENV_VERIFY_TOKEN: &str = "EMO_WHATSAPP_VERIFY_TOKEN";
pub const ENV_APP_SECRET: &str = "EMO_WHATSAPP_APP_SECRET";
pub const ENV_GATEWAY_TOKEN: &str = "EMO_WEBHOOK_GATEWAY_TOKEN";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_WHATSAPP_SEND_AUTHORIZED";
pub const ENV_ALLOWED_RECIPIENTS: &str = "EMO_WHATSAPP_ALLOWED_RECIPIENTS";
pub const ENV_CONNECTIONS_JSON: &str = "EMO_WEBHOOK_CONNECTIONS_JSON";

/// `emo whatsapp` subcommands.
#[derive(Debug, clap::Subcommand)]
pub enum WhatsappCommand {
    /// Start the owner-operated callback gateway (a separate process).
    Gateway(GatewayArgs),
    /// Verify the owner's WhatsApp Cloud configuration end to end.
    Doctor(DoctorArgs),
}

/// The arguments of `emo whatsapp gateway`.
#[derive(Debug, clap::Args)]
pub struct GatewayArgs {
    /// Path to the PEM certificate chain the owner obtained.
    #[arg(long, value_name = "PATH", env = "EMO_WHATSAPP_GATEWAY_CERT")]
    pub certificate: PathBuf,
    /// Path to the PEM private key that matches the certificate.
    #[arg(long, value_name = "PATH", env = "EMO_WHATSAPP_GATEWAY_KEY")]
    pub private_key: PathBuf,
    /// The daemon's private Unix socket path. Defaults to the resolved home's
    /// `run/webhook.sock`.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// The public path this gateway serves.
    #[arg(long, value_name = "PATH", default_value = "/whatsapp")]
    pub public_path: String,
    /// The webhook connection id this gateway serves.
    ///
    /// The daemon's private socket routes on
    /// `/v1/webhooks/whatsapp/<connection-id>`. The gateway rewrites the
    /// public path into that route, so this id must name the connection the
    /// owner configured in `EMO_WEBHOOK_CONNECTIONS_JSON`.
    #[arg(long, value_name = "ID", env = "EMO_WHATSAPP_GATEWAY_CONNECTION_ID")]
    pub connection_id: String,
    /// The loopback port to listen on.
    #[arg(long, value_name = "PORT", default_value = "8443")]
    pub port: u16,
}

/// The arguments of `emo whatsapp doctor`.
#[derive(Debug, clap::Args)]
pub struct DoctorArgs {
    /// Print a machine-readable report instead of the human summary.
    #[arg(long)]
    pub json: bool,
    /// Verify that a public callback URL reaches the gateway by sending one
    /// synthetic challenge request. The request carries no message body.
    #[arg(long, value_name = "URL")]
    pub callback_url: Option<String>,
}

/// One metadata-only check result.
///
/// A check reports whether a piece of the owner's configuration is present
/// and well-formed. It never reports the value: no token, no secret, no
/// phone number, and no message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

/// The outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// The check could not run here, for example because it needs a live
    /// callback URL the owner did not supply.
    NotChecked,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::NotChecked => "not_checked",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The full metadata-only report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    /// Whether every check that could run passed.
    pub fn is_healthy(&self) -> bool {
        self.checks
            .iter()
            .all(|check| !matches!(check.status, Status::Fail))
    }

    /// The failed checks, by name.
    pub fn failures(&self) -> Vec<&'static str> {
        self.checks
            .iter()
            .filter(|check| matches!(check.status, Status::Fail))
            .map(|check| check.name)
            .collect()
    }
}

/// Whether an environment variable is present and non-empty.
///
/// The value is never read into the report, never printed, and never
/// compared against anything the owner supplied.
fn present(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Run the offline configuration checks.
///
/// Every check reads a variable name and reports only presence and shape.
pub fn check_configuration() -> Report {
    let mut checks = Vec::new();

    // The Cloud API access token. Only its presence is reported.
    checks.push(if present(ENV_ACCESS_TOKEN) {
        Check {
            name: "app_token_present",
            status: Status::Pass,
            detail: format!("{ENV_ACCESS_TOKEN} is set"),
        }
    } else {
        Check {
            name: "app_token_present",
            status: Status::Fail,
            detail: format!("{ENV_ACCESS_TOKEN} is not set"),
        }
    });

    // The bound business number. The id itself is metadata, not a secret,
    // but it still identifies a specific business number, so only its
    // presence and shape are reported.
    let phone_number_id = std::env::var_os(ENV_PHONE_NUMBER_ID)
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    checks.push(if !phone_number_id.is_empty() {
        Check {
            name: "phone_number_id_bound",
            status: Status::Pass,
            detail: format!("{ENV_PHONE_NUMBER_ID} is set and identifies one business number"),
        }
    } else {
        Check {
            name: "phone_number_id_bound",
            status: Status::Fail,
            detail: format!("{ENV_PHONE_NUMBER_ID} is not set"),
        }
    });

    // The webhook signature secret. Its presence is what matters; the value
    // is never read into the report.
    checks.push(if present(ENV_APP_SECRET) {
        Check {
            name: "signature_secret_present",
            status: Status::Pass,
            detail: format!("{ENV_APP_SECRET} is set"),
        }
    } else {
        Check {
            name: "signature_secret_present",
            status: Status::Fail,
            detail: format!("{ENV_APP_SECRET} is not set"),
        }
    });

    // The GET challenge token.
    checks.push(if present(ENV_VERIFY_TOKEN) {
        Check {
            name: "verify_token_present",
            status: Status::Pass,
            detail: format!("{ENV_VERIFY_TOKEN} is set"),
        }
    } else {
        Check {
            name: "verify_token_present",
            status: Status::Fail,
            detail: format!("{ENV_VERIFY_TOKEN} is not set"),
        }
    });

    // The local forwarder token the gateway injects toward the daemon.
    checks.push(if present(ENV_GATEWAY_TOKEN) {
        Check {
            name: "gateway_token_present",
            status: Status::Pass,
            detail: format!("{ENV_GATEWAY_TOKEN} is set"),
        }
    } else {
        Check {
            name: "gateway_token_present",
            status: Status::Fail,
            detail: format!("{ENV_GATEWAY_TOKEN} is not set"),
        }
    });

    // The explicit outbound authorization.
    let authorized = std::env::var(ENV_SEND_AUTHORIZED)
        .map(|value| value.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    checks.push(if authorized {
        Check {
            name: "send_authorized",
            status: Status::Pass,
            detail: format!("{ENV_SEND_AUTHORIZED} is explicitly true"),
        }
    } else {
        Check {
            name: "send_authorized",
            status: Status::Fail,
            detail: format!("{ENV_SEND_AUTHORIZED} is not explicitly true"),
        }
    });

    // The outbound recipient allowlist. Its presence and count are reported;
    // the recipients themselves are not.
    let recipients = std::env::var(ENV_ALLOWED_RECIPIENTS)
        .map(|value| {
            value
                .split(',')
                .filter(|entry| !entry.trim().is_empty())
                .count()
        })
        .unwrap_or(0);
    checks.push(if recipients == 0 {
        Check {
            name: "recipient_allowlist_present",
            status: Status::Fail,
            detail: format!("{ENV_ALLOWED_RECIPIENTS} lists no recipients"),
        }
    } else {
        Check {
            name: "recipient_allowlist_present",
            status: Status::Pass,
            detail: format!("{ENV_ALLOWED_RECIPIENTS} lists {recipients} recipient(s)"),
        }
    });

    Report { checks }
}

/// The JSON form of the report.
///
/// Every field is metadata. The shape deliberately has no key that could
/// carry a secret or a body, so the report can be logged or attached to a
/// ticket as-is.
pub fn report_json(report: &Report) -> serde_json::Value {
    serde_json::json!({
        "channel": "whatsapp",
        "healthy": report.is_healthy(),
        "failed_checks": report.failures(),
        "checks": report
            .checks
            .iter()
            .map(|check| serde_json::json!({
                "name": check.name,
                "status": check.status.as_str(),
                "detail": check.detail,
            }))
            .collect::<Vec<_>>(),
    })
}

/// Print the human-readable report.
pub fn print_report(report: &Report) {
    println!("WhatsApp Cloud configuration");
    for check in &report.checks {
        println!("  {}: {} ({})", check.name, check.status, check.detail);
    }
    if report.is_healthy() {
        println!("result: PASS");
    } else {
        println!("result: FAIL ({})", report.failures().join(", "));
    }
    println!(
        "note: this check verifies local configuration only. Meta's account, subscription, \
         template, and delivery state are not checked here."
    );
}

/// Start the owner-operated gateway process.
///
/// The command runs in the foreground and returns only when the owner stops
/// it. It never forks into the background and never registers itself as a
/// service.
pub async fn run_gateway(
    args: GatewayArgs,
    socket_default: PathBuf,
) -> Result<std::process::ExitCode, EmoError> {
    let socket_path = args.socket.unwrap_or(socket_default);
    let gateway_token = std::env::var(ENV_GATEWAY_TOKEN)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            EmoError::InvalidInput(format!("{ENV_GATEWAY_TOKEN} is required for the gateway"))
        })?;
    let app_secret = std::env::var(ENV_APP_SECRET)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            EmoError::InvalidInput(format!("{ENV_APP_SECRET} is required for the gateway"))
        })?;
    let config = emo_whatsapp_gateway::GatewayConfig {
        public_path: args.public_path,
        connection_id: args.connection_id,
        socket_path,
        gateway_token: zeroize::Zeroizing::new(gateway_token),
        app_secret: zeroize::Zeroizing::new(app_secret),
        listen: emo_whatsapp_gateway::GatewayConfig::loopback(args.port),
        max_connections: 64,
    };
    config
        .validate()
        .map_err(|error| EmoError::InvalidInput(error.to_string()))?;

    let material = emo_whatsapp_gateway::read_tls_material(&args.certificate, &args.private_key)
        .map_err(|error| {
            EmoError::InvalidInput(format!(
                "could not read the owner-supplied TLS material ({}); the gateway needs a \
                 certificate the owner's own edge already trusts",
                error.kind()
            ))
        })?;
    let tls = std::sync::Arc::new(emo_whatsapp_gateway::server_config(&material).map_err(
        |error| EmoError::InvalidInput(format!("the TLS material is unusable: {}", error.kind())),
    )?);
    drop(material);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("the terminate signal is available");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        let _ = shutdown_tx.send(true);
    });

    eprintln!(
        "emo whatsapp gateway listening on https://127.0.0.1:{}{} (loopback only; the public edge is yours)",
        args.port, config.public_path
    );
    eprintln!(
        "forwarding to the daemon's private socket at {}",
        config.socket_path.display()
    );

    emo_whatsapp_gateway::serve(config, tls, shutdown_rx)
        .await
        .map_err(|error| EmoError::Channel(format!("the gateway stopped: {error}")))?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// Run the WhatsApp doctor.
pub async fn run_doctor(args: DoctorArgs, json: bool) -> Result<std::process::ExitCode, EmoError> {
    let mut report = check_configuration();

    // The live callback path is checked only when the owner supplies the URL.
    // The synthetic challenge carries no message body: it asks the gateway to
    // answer Meta's GET challenge, and the answer is compared against the
    // owner's own verify token without the token ever being printed.
    match &args.callback_url {
        Some(url) => {
            let check = check_callback(url).await;
            report.checks.push(check);
        }
        None => report.checks.push(Check {
            name: "callback_reachable",
            status: Status::NotChecked,
            detail: "no callback URL was supplied; pass --callback-url to check the live path"
                .to_owned(),
        }),
    }

    if args.json || json {
        println!("{}", serde_json::to_string_pretty(&report_json(&report))?);
    } else {
        print_report(&report);
    }
    Ok(if report.is_healthy() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    })
}

/// Check that a public callback URL answers Meta's GET challenge.
///
/// The request carries a synthetic challenge value and the owner's own verify
/// token. The verify token is sent to the owner's own callback, never printed
/// and never written anywhere.
async fn check_callback(url: &str) -> Check {
    let Ok(parsed) = url::Url::parse(url) else {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: "the callback URL is not a valid URL".to_owned(),
        };
    };
    if parsed.scheme() != "https" {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: "the callback URL must use HTTPS; Meta rejects plain HTTP callbacks".to_owned(),
        };
    }
    let Some(verify_token) = std::env::var(ENV_VERIFY_TOKEN)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: format!("{ENV_VERIFY_TOKEN} is not set, so the challenge cannot be answered")
                .to_owned(),
        };
    };
    // The synthetic challenge is a fixed, non-secret value. It proves the
    // path answers a challenge; it never carries a message body.
    let challenge = "emo-doctor-synthetic-challenge";
    let mut target = parsed.clone();
    target
        .query_pairs_mut()
        .append_pair("hub.mode", "subscribe")
        .append_pair("hub.verify_token", &verify_token)
        .append_pair("hub.challenge", challenge);
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return Check {
                name: "callback_reachable",
                status: Status::Fail,
                detail: "the HTTPS client could not be constructed".to_owned(),
            };
        }
    };
    let response = match client.get(target.as_str()).send().await {
        Ok(response) => response,
        Err(_) => {
            return Check {
                name: "callback_reachable",
                status: Status::Fail,
                detail: "the callback URL did not answer the synthetic challenge".to_owned(),
            };
        }
    };
    let status = response.status();
    let Ok(body) = response.text().await else {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: "the callback URL answered without a readable body".to_owned(),
        };
    };
    if !status.is_success() {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: format!("the callback URL answered HTTP {status}"),
        };
    }
    if body.trim() != challenge {
        return Check {
            name: "callback_reachable",
            status: Status::Fail,
            detail: "the callback URL did not echo the synthetic challenge".to_owned(),
        };
    }
    Check {
        name: "callback_reachable",
        status: Status::Pass,
        detail: "the callback URL answered the synthetic challenge with the exact value".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_shape_carries_no_body_shaped_key() {
        let report = Report {
            checks: vec![Check {
                name: "app_token_present",
                status: Status::Pass,
                detail: "EMO_WHATSAPP_ACCESS_TOKEN is set".to_owned(),
            }],
        };
        let rendered = serde_json::to_string(&report_json(&report)).unwrap();
        for forbidden in ["\"body\"", "\"text\"", "\"content\"", "\"payload\""] {
            assert!(!rendered.contains(forbidden), "{forbidden}");
        }
        assert!(rendered.contains("app_token_present"));
    }

    #[test]
    fn a_failed_check_fails_the_report_and_names_the_check() {
        let report = Report {
            checks: vec![
                Check {
                    name: "app_token_present",
                    status: Status::Pass,
                    detail: "ok".to_owned(),
                },
                Check {
                    name: "signature_secret_present",
                    status: Status::Fail,
                    detail: "missing".to_owned(),
                },
            ],
        };
        assert!(!report.is_healthy());
        assert_eq!(report.failures(), vec!["signature_secret_present"]);
    }

    #[test]
    fn a_not_checked_check_is_neither_a_pass_nor_a_failure() {
        let report = Report {
            checks: vec![Check {
                name: "callback_reachable",
                status: Status::NotChecked,
                detail: "not supplied".to_owned(),
            }],
        };
        assert!(report.is_healthy());
        assert!(report.failures().is_empty());
    }

    #[tokio::test]
    async fn a_non_https_callback_url_is_refused_before_any_request() {
        let check = check_callback("http://example.test/whatsapp").await;
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("HTTPS"));
    }

    #[tokio::test]
    async fn a_malformed_callback_url_is_refused() {
        let check = check_callback("not a url").await;
        assert_eq!(check.status, Status::Fail);
    }
}
