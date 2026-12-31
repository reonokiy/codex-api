use anyhow::{Context, bail};
use axum::serve::ListenerExt;
use clap::{Parser, Subcommand};
use codex_api_gateway::{
    server::{Gateway, router},
    settings::load_backend_with_device_login,
    siwc::{Credential, Siwc},
};
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

#[derive(Parser)]
#[command(
    version,
    about = "Responses API gateway using pinned Codex Rust libraries"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    #[arg(long, env = "CODEX_HOME", global = true)]
    codex_home: Option<PathBuf>,
    /// Sign in with ChatGPT: seed of the ids sent in place of the client's
    /// [default: 0].
    #[arg(long, env = "CODEX_GATEWAY_SIWC_SEED")]
    siwc_seed: Option<String>,
    #[arg(long, default_value_t=4, value_parser=clap::value_parser!(u16).range(1..))]
    max_concurrency: u16,
    #[arg(long, default_value_t=300, value_parser=clap::value_parser!(u64).range(1..))]
    timeout_seconds: u64,
    /// Maximum HTTP body, decoded zstd body, and WebSocket message/frame size in bytes.
    #[arg(long, env = "CODEX_GATEWAY_MAX_REQUEST_BYTES", default_value_t = 64 * 1024 * 1024, value_parser = parse_request_bytes)]
    max_request_bytes: usize,
    /// Allow restricted account, stored-data, and proxy APIs (disabled by default).
    #[arg(long, env = "CODEX_GATEWAY_RESTRICTED_API", action = clap::ArgAction::Set,
        num_args = 0..=1, require_equals = true, default_missing_value = "true",
        default_value_t = false)]
    restricted_api: bool,
}
#[derive(Subcommand)]
enum Command {
    /// Sign in with ChatGPT: send Responses and models on your ChatGPT plan.
    Siwc {
        #[command(subcommand)]
        action: SiwcAction,
    },
}
#[derive(Subcommand)]
enum SiwcAction {
    /// Sign in with a browser and store the login in CODEX_HOME/siwc.json.
    Login,
    /// Store an existing login: OpenAI's credential record or pi's auth.json.
    Import {
        /// JSON file; standard input when omitted or `-`.
        file: Option<PathBuf>,
    },
}

async fn siwc(home: PathBuf, action: SiwcAction) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&home)
        .await
        .context("creating CODEX_HOME")?;
    let siwc = Siwc::new(&home);
    match action {
        SiwcAction::Login => {
            let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
            if let Some(account) = siwc.login(&factory, "https://auth.openai.com").await? {
                eprintln!("Signed in as {account}.");
            }
        }
        SiwcAction::Import { file } => {
            let json = match file.filter(|path| path.as_os_str() != "-") {
                Some(path) => std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                None => std::io::read_to_string(std::io::stdin()).context("reading stdin")?,
            };
            let credential = Credential::import(&json)?;
            siwc.save(&credential).await?;
            if let Some(account) = credential.account() {
                eprintln!("Imported the login of {account}.");
            }
        }
    }
    eprintln!("Saved. Restart a gateway that had no siwc.json.");
    Ok(())
}

fn parse_request_bytes(value: &str) -> Result<usize, String> {
    let bytes = value.parse::<usize>().map_err(|e| e.to_string())?;
    if bytes == 0 || bytes > isize::MAX as usize {
        return Err("must be between 1 and isize::MAX bytes".into());
    }
    Ok(bytes)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "codex_api_gateway=info".into()),
        )
        .init();
    let args = Args::parse();
    let home = |codex_home: Option<PathBuf>| {
        anyhow::Ok(match codex_home {
            Some(path) => path,
            None => PathBuf::from(
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .context("set CODEX_HOME")?,
            )
            .join(".codex"),
        })
    };
    if let Some(Command::Siwc { action }) = args.command {
        return siwc(home(args.codex_home)?, action).await;
    }
    let key = std::env::var("CODEX_GATEWAY_API_KEY").ok();
    if key.as_ref().is_some_and(|v| v.trim().is_empty()) {
        bail!("CODEX_GATEWAY_API_KEY must not be empty");
    }
    if !args.listen.ip().is_loopback() && key.is_none() {
        bail!("Set CODEX_GATEWAY_API_KEY before listening outside loopback");
    }
    let timeout = Duration::from_secs(args.timeout_seconds);
    // One listener for signals from here on: tokio replaces the default action
    // for good, and loading may wait for someone to sign in.
    let mut stop = Box::pin(stop_signal());
    let load = async {
        let home = home(args.codex_home)?;
        let mut backend = load_backend_with_device_login(home, args.listen, key.clone()).await?;
        if let (Some(siwc), Some(seed)) = (&mut backend.siwc, &args.siwc_seed) {
            siwc.set_id_seed(seed);
        }
        let models = backend
            .model_catalog(timeout.min(Duration::from_secs(30)))
            .await?;
        anyhow::Ok((backend, models))
    };
    let (backend, models) = tokio::select! {
        loaded = load => loaded?,
        () = &mut stop => return Ok(()),
    };
    let transfers = std::env::var("CODEX_GATEWAY_PUBLIC_URL")
        .ok()
        .map(|url| {
            codex_api_gateway::transfers::Transfers::new(backend.factory.clone(), &url, timeout)
        })
        .transpose()?;
    let telemetry =
        tokio::task::spawn_blocking(codex_api_gateway::telemetry::Telemetry::from_env).await??;
    let gateway = Gateway {
        allow_restricted_api: args.restricted_api,
        telemetry: telemetry.clone(),
        backend,
        models,
        key,
        concurrency: Arc::new(tokio::sync::Semaphore::new(usize::from(
            args.max_concurrency,
        ))),
        timeout,
        max_request_bytes: args.max_request_bytes,
        transfers,
    };
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen=%listener.local_addr()?, allow_restricted_api=args.restricted_api, "Codex Responses gateway ready");
    let listener = listener.tap_io(|socket| {
        if let Err(error) = socket.set_nodelay(true) {
            tracing::debug!(%error, "Could not enable TCP_NODELAY on accepted socket");
        }
    });
    axum::serve(listener, router(gateway))
        .with_graceful_shutdown(stop)
        .await?;
    if let Some(telemetry) = telemetry {
        tokio::task::spawn_blocking(move || telemetry.shutdown()).await?;
    }
    Ok(())
}

/// SIGINT or SIGTERM.
async fn stop_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_api_is_opt_in() {
        // Inspect the CLI definition so an inherited environment cannot change
        // the assertion about the default, or mask a missing flag.
        use clap::CommandFactory;
        let command = Args::command();
        let argument = command
            .get_arguments()
            .find(|arg| arg.get_id() == "restricted_api")
            .unwrap();
        assert_eq!(argument.get_long(), Some("restricted-api"));
        assert_eq!(
            argument.get_env(),
            Some(std::ffi::OsStr::new("CODEX_GATEWAY_RESTRICTED_API"))
        );
        let defaults = command
            .mut_arg("restricted_api", |arg| arg.env(None::<&str>))
            .try_get_matches_from(["gateway"])
            .unwrap();
        assert!(!defaults.get_flag("restricted_api"));
        for flag in ["--restricted-api", "--restricted-api=true"] {
            let args = Args::try_parse_from(["gateway", flag]).unwrap();
            assert!(args.restricted_api);
        }
        let args = Args::try_parse_from(["gateway", "--restricted-api=false"]).unwrap();
        assert!(!args.restricted_api);
    }

    #[test]
    fn request_limit_defaults_to_64_mib() {
        use clap::CommandFactory;
        let command = Args::command();
        let argument = command
            .get_arguments()
            .find(|arg| arg.get_id() == "max_request_bytes")
            .unwrap();
        assert_eq!(
            argument.get_default_values(),
            &[std::ffi::OsString::from("67108864")]
        );
    }

    #[test]
    fn request_limit_cli_validation() {
        for value in ["1", "16777216", "67108864"] {
            let args = Args::try_parse_from(["gateway", "--max-request-bytes", value]).unwrap();
            assert_eq!(args.max_request_bytes, value.parse::<usize>().unwrap());
        }
        for value in ["0", "-1", "invalid", "18446744073709551615"] {
            assert!(Args::try_parse_from(["gateway", "--max-request-bytes", value]).is_err());
        }
    }
}
