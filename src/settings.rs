use crate::{backend::Backend, server::sign_in_router, siwc::Siwc};
use anyhow::{Context, bail};
use codex_config::config_toml::ConfigToml;
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_login::{AuthConfig, AuthManager, AuthRouteConfig, ServerOptions};
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::net::TcpListener;

const DEVICE_LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SIWC_AUTH_URL: &str = "https://auth.openai.com";
/// Between device code requests after one failed, as long as Docker waits at
/// most between restarts.
const DEVICE_LOGIN_RETRY: Duration = Duration::from_secs(60);

pub async fn load_backend(codex_home: PathBuf) -> anyhow::Result<Backend> {
    load_backend_inner(codex_home, None).await
}

/// Bootstrap an unattended gateway. A Codex login or a Sign in with ChatGPT
/// login is enough. With neither, it asks for one in its logs, the Codex device
/// code and Sign in with ChatGPT at once, and serves the latter's callback on
/// `listen`, behind the gateway `key`.
pub async fn load_backend_with_device_login(
    codex_home: PathBuf,
    listen: SocketAddr,
    key: Option<String>,
) -> anyhow::Result<Backend> {
    load_backend_inner(codex_home, Some((listen, key))).await
}

async fn load_backend_inner(
    codex_home: PathBuf,
    ask: Option<(SocketAddr, Option<String>)>,
) -> anyhow::Result<Backend> {
    let codex_home = std::path::absolute(codex_home)?;
    let mut siwc = Siwc::open(&codex_home).await?;
    let stack = codex_config::loader::load_config_layers_state(
        codex_exec_server::LOCAL_FS.as_ref(),
        &codex_home,
        None,
        &[],
        codex_config::LoaderOverrides::default(),
        &codex_config::NoopThreadConfigLoader,
    )
    .await
    .context("loading Codex configuration layers")?;
    let config: ConfigToml = stack
        .effective_config()
        .try_into()
        .context("invalid Codex configuration")?;
    let requirements = stack.requirements();
    let mut features = codex_features::Features::from_sources(
        codex_features::FeatureConfigSource {
            features: config.features.as_ref(),
            ..Default::default()
        },
        Default::default(),
        Default::default(),
    );
    if let Some(required) = requirements.feature_requirements.as_ref() {
        features.apply_map(&required.value.entries);
    }
    let factory = HttpClientFactory::new(
        if features.enabled(codex_features::Feature::RespectSystemProxy) {
            OutboundProxyPolicy::RespectSystemProxy
        } else {
            OutboundProxyPolicy::ReqwestDefault
        },
    );
    let chatgpt_base_url = requirements
        .chatgpt_base_url
        .as_ref()
        .map(|v| v.value.clone())
        .or(config.chatgpt_base_url.clone())
        .unwrap_or_else(|| "https://chatgpt.com/backend-api".into());
    let auth_config = AuthConfig {
        codex_home,
        auth_credentials_store_mode: requirements
            .cli_auth_credentials_store
            .as_ref()
            .map(|v| v.value)
            .or(config.cli_auth_credentials_store)
            .unwrap_or_default(),
        keyring_backend_kind: if features.enabled(codex_features::Feature::SecretAuthStorage) {
            codex_login::AuthKeyringBackendKind::Secrets
        } else {
            codex_login::AuthKeyringBackendKind::Direct
        },
        forced_login_method: config.forced_login_method,
        forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id.map(|v| v.into_vec()),
        chatgpt_base_url: Some(chatgpt_base_url.clone()),
        managed_auth_policy: requirements.managed_auth_policy(),
        auth_route_config: AuthRouteConfig::from_http_client_factory(factory.clone()),
    };
    auth_config.validate()?;
    let mut auth = AuthManager::shared_from_auth_config(auth_config.clone(), false).await?;
    // Either login is enough to start; never prompt over one.
    if let Some((listen, key)) = ask
        && siwc.is_none()
        && auth.auth_cached().is_none()
    {
        // Never replace an existing, unreadable or invalid credential file with a new login.
        match tokio::fs::symlink_metadata(auth_config.codex_home.join("auth.json")).await {
            Ok(_) => bail!(
                "auth.json exists but no usable Codex login was found; repair the credentials before restarting"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking auth.json before device login"),
        }
        let opts = device_login_options(&auth_config)?;
        tokio::fs::create_dir_all(&auth_config.codex_home)
            .await
            .context("creating CODEX_HOME for a login")?;
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen} for a sign-in"))?;
        let chatgpt = Siwc::new(&auth_config.codex_home);
        siwc = first_login(opts, chatgpt, &factory, SIWC_AUTH_URL, listener, key).await?;
        if siwc.is_none() {
            auth = AuthManager::shared_from_auth_config(auth_config, false).await?;
        }
    }
    match auth.auth_cached() {
        Some(cached) if !cached.is_chatgpt_auth() => bail!(
            "This gateway requires a ChatGPT Codex login; current credentials are not subscription login credentials."
        ),
        None if siwc.is_none() => {
            bail!("No Codex login found. Run `codex login` with this CODEX_HOME first.")
        }
        None => tracing::info!(
            "Using Sign in with ChatGPT without a Codex login; only Responses and models work"
        ),
        Some(_) => {}
    }
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(None),
        Some(Arc::clone(&auth)),
    );
    Ok(Backend {
        provider,
        auth,
        factory,
        api_transport: Default::default(),
        chatgpt_base_url,
        platform_base_url: "https://api.openai.com/v1".into(),
        auth_base_url: SIWC_AUTH_URL.into(),
        subscription_only: true,
        compression: features.enabled(codex_features::Feature::EnableRequestCompression),
        agent_identity_policy: if features.enabled(codex_features::Feature::UseAgentIdentity) {
            codex_login::AgentIdentityAuthPolicy::ChatGptAuth
        } else {
            codex_login::AgentIdentityAuthPolicy::JwtOnly
        },
        siwc,
    })
}

fn device_login_options(config: &AuthConfig) -> anyhow::Result<ServerOptions> {
    if !config.is_login_method_allowed(codex_protocol::config_types::ForcedLoginMethod::Chatgpt) {
        bail!("ChatGPT device login is disabled by the Codex authentication configuration");
    }
    let mut opts = ServerOptions::new(
        config.codex_home.clone(),
        codex_login::oauth_client_id(),
        config.effective_chatgpt_workspaces(),
        config.auth_credentials_store_mode,
        config.keyring_backend_kind,
        config.auth_route_config.clone(),
    );
    opts.open_browser = false;
    Ok(opts)
}

/// Ask for a Codex login and Sign in with ChatGPT at once. The first one wins:
/// the latter's login is returned, or `None` after a Codex login was stored.
async fn first_login(
    opts: ServerOptions,
    siwc: Siwc,
    factory: &HttpClientFactory,
    siwc_auth_url: &str,
    listener: TcpListener,
    key: Option<String>,
) -> anyhow::Result<Option<Siwc>> {
    eprintln!("No login found. Sign in with either one of the two below.");
    siwc.start_sign_in(factory, siwc_auth_url, None)?;
    let waiting = siwc.clone();
    axum::serve(listener, sign_in_router(siwc.clone(), key))
        .with_graceful_shutdown(async move {
            tokio::select! {
                () = waiting.signed_in() => {}
                () = codex_device_login(opts) => {}
            }
        })
        .await?;
    if siwc.pending_sign_in().is_none() {
        return Ok(Some(siwc));
    }
    siwc.cancel_sign_in();
    Ok(None)
}

/// Offer the Codex device login until it succeeds: a new code when one expires or
/// a request fails. A restart would void the Sign in with ChatGPT link beside it.
async fn codex_device_login(opts: ServerOptions) {
    loop {
        match login_with_timeout(opts.clone(), DEVICE_LOGIN_TIMEOUT).await {
            Ok(()) => return,
            Err(error) if error.is::<tokio::time::error::Elapsed>() => {}
            Err(error) => {
                eprintln!(
                    "Codex device login failed, trying again in {} seconds: {error:#}",
                    DEVICE_LOGIN_RETRY.as_secs()
                );
                tokio::time::sleep(DEVICE_LOGIN_RETRY).await;
            }
        }
    }
}

async fn login_with_timeout(opts: ServerOptions, timeout: Duration) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&opts.codex_home)
        .await
        .context("creating CODEX_HOME for device login")?;
    tracing::info!(
        timeout_seconds = timeout.as_secs(),
        "No Codex login found; starting device code login"
    );
    tokio::time::timeout(timeout, async {
        let code = codex_login::request_device_code(&opts)
            .await
            .context("requesting device code; enable device code login in ChatGPT security settings or workspace permissions")?;
        // Print directly so the login instructions remain visible even with RUST_LOG=off.
        eprintln!(
            "Open {} and enter code {} to sign in.\nComplete login within {} seconds. Only use this code if you started this gateway.",
            code.verification_url, code.user_code, timeout.as_secs()
        );
        codex_login::complete_device_code_login(opts, code)
            .await
            .context("completing device code login")
    })
    .await
    .with_context(|| {
        format!(
            "Device code login timed out after {} seconds",
            timeout.as_secs()
        )
    })??;
    tracing::info!("Device code login saved; starting gateway");
    Ok(())
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
