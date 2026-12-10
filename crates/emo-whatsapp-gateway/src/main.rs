//! `emo-whatsapp-gateway`: the owner-operated WhatsApp Cloud callback edge.
//!
//! This is a **separate process** from `emo-daemon`. It never becomes a
//! resident service and it never runs inside the daemon. The owner starts it
//! explicitly, for as long as they want the callback path up.
//!
//! It binds a loopback TLS listener only. The owner reaches it through their
//! own edge: a reverse proxy they operate, a `cloudflared` tunnel they start
//! themselves, or a host-level port forward. This process never launches a
//! tunnel, never registers a webhook with Meta, and never owns public
//! infrastructure.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use emo_whatsapp_gateway::{GatewayConfig, TlsMaterial, read_tls_material, serve, server_config};
use zeroize::Zeroizing;

/// Environment variable names. Values only; no credential is ever printed.
const ENV_SOCKET: &str = "EMO_WEBHOOK_SOCKET";
const ENV_GATEWAY_TOKEN: &str = "EMO_WEBHOOK_GATEWAY_TOKEN";
const ENV_APP_SECRET: &str = "EMO_WHATSAPP_APP_SECRET";
const ENV_PUBLIC_PATH: &str = "EMO_WHATSAPP_GATEWAY_PATH";
const ENV_CONNECTION_ID: &str = "EMO_WHATSAPP_GATEWAY_CONNECTION_ID";
const ENV_PORT: &str = "EMO_WHATSAPP_GATEWAY_PORT";
const ENV_CERT: &str = "EMO_WHATSAPP_GATEWAY_CERT";
const ENV_KEY: &str = "EMO_WHATSAPP_GATEWAY_KEY";

#[derive(Debug, clap::Parser)]
#[command(
    name = "emo-whatsapp-gateway",
    about = "Owner-operated WhatsApp Cloud callback gateway"
)]
struct Args {
    /// Path to the PEM certificate chain the owner obtained.
    #[arg(long, value_name = "PATH", env = ENV_CERT)]
    certificate: PathBuf,
    /// Path to the PEM private key that matches the certificate.
    #[arg(long, value_name = "PATH", env = ENV_KEY)]
    private_key: PathBuf,
    /// The daemon's private Unix socket path.
    #[arg(long, value_name = "PATH", env = ENV_SOCKET)]
    socket: Option<PathBuf>,
    /// The public path this gateway serves.
    #[arg(long, value_name = "PATH", env = ENV_PUBLIC_PATH, default_value = "/whatsapp")]
    public_path: String,
    /// The webhook connection id this gateway serves.
    ///
    /// The daemon's private socket routes on
    /// `/v1/webhooks/whatsapp/<connection-id>`. The gateway rewrites the
    /// public path into that route, so this id must name the connection the
    /// owner configured in `EMO_WEBHOOK_CONNECTIONS_JSON`.
    #[arg(long, value_name = "ID", env = ENV_CONNECTION_ID)]
    connection_id: String,
    /// The loopback port to listen on.
    #[arg(long, value_name = "PORT", env = ENV_PORT, default_value = "8443")]
    port: u16,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("emo-whatsapp-gateway: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), String> {
    let socket_path = args.socket.unwrap_or_else(default_socket_path);
    let gateway_token = env_secret(ENV_GATEWAY_TOKEN)?;
    let app_secret = env_secret(ENV_APP_SECRET)?;
    let port = args.port;
    let config = GatewayConfig {
        public_path: args.public_path,
        connection_id: args.connection_id,
        socket_path,
        gateway_token,
        app_secret,
        listen: GatewayConfig::loopback(port),
        max_connections: 64,
    };
    config.validate().map_err(|error| error.to_string())?;

    let material: TlsMaterial =
        read_tls_material(&args.certificate, &args.private_key).map_err(|error| {
            format!(
                "could not read the owner-supplied TLS material ({}); the gateway needs a certificate the owner's own edge already trusts",
                error.kind()
            )
        })?;
    let tls = Arc::new(server_config(&material).map_err(|error| error.to_string())?);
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

    // The startup line names the loopback address and the public path. It
    // carries no token, no secret, no body, and no query.
    eprintln!(
        "emo-whatsapp-gateway listening on https://127.0.0.1:{port}{} (loopback only; the public edge is yours)",
        config.public_path
    );
    eprintln!(
        "forwarding to the daemon's private socket at {}",
        config.socket_path.display()
    );

    serve(config, tls, shutdown_rx)
        .await
        .map_err(|error| format!("gateway stopped: {error}"))
}

fn env_secret(name: &str) -> Result<Zeroizing<String>, String> {
    let value = std::env::var(name).map_err(|_| format!("{name} is required"))?;
    if value.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    Ok(Zeroizing::new(value))
}

fn default_socket_path() -> PathBuf {
    let base = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("emo");
    base.join("run").join("webhook.sock")
}
