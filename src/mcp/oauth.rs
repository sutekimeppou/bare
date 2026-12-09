use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession,
    CredentialRefreshGuard, CredentialStore, OAuthClientConfig, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::time::timeout;

use crate::auth::{lock_credentials, wait_for_callback};
use crate::config::{McpOAuth, expand_env, is_loopback};
use crate::session::{read_json, write_json};

const CALLBACK_PORT: u16 = 8765;

#[derive(Deserialize, Serialize)]
struct Record {
    credentials: StoredCredentials,
    challenge: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(root: &Path, name: &str, url: &str) -> Self {
        let key = Sha256::digest(format!("{name}\n{url}").as_bytes());
        let path = root.join("mcp-auth").join(format!("{key:x}.json"));
        Self { path }
    }

    fn read(&self) -> Result<Option<Record>> {
        if self.path.try_exists()? {
            Ok(Some(read_json(&self.path)?))
        } else {
            Ok(None)
        }
    }

    async fn lock(&self) -> Result<File> {
        fs::create_dir_all(
            self.path
                .parent()
                .context("MCP credential file has no directory")?,
        )?;
        lock_credentials(
            &self.path.with_extension("lock"),
            Duration::from_secs(15),
            "MCP",
        )
        .await
    }

    fn remove(&self) -> std::io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub async fn logout(&self) -> Result<()> {
        let _lock = self.lock().await?;
        self.remove()?;
        Ok(())
    }

    pub async fn manager(
        &self,
        url: &str,
        settings: Option<&McpOAuth>,
    ) -> Result<Option<AuthorizationManager>> {
        let Some(record) = self.read()? else {
            return Ok(None);
        };
        let mut manager = manager(url).await?;
        let metadata = manager
            .resolve_metadata_from_challenge(record.challenge.as_deref())
            .await?;
        manager.set_metadata(metadata.metadata);
        manager.set_credential_store(self.clone());
        if !manager.initialize_from_store().await? {
            return Ok(None);
        }

        if let Some(settings) = settings {
            if let Some(client_id) = &settings.client_id {
                ensure!(
                    client_id == &record.credentials.client_id,
                    "MCP client ID changed; sign in again"
                );
            }
            if let Some(secret) = &settings.client_secret {
                let config = OAuthClientConfig::new(
                    record.credentials.client_id,
                    callback_url(Some(settings))?.to_string(),
                )
                .with_client_secret(expand_env(secret)?);
                manager.configure_client(config)?;
            }
        }
        Ok(Some(manager))
    }
}

#[async_trait::async_trait]
impl CredentialStore for Store {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.read()
            .map(|record| record.map(|record| record.credentials))
            .map_err(store_error)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let challenge = self
            .read()
            .map_err(store_error)?
            .and_then(|record| record.challenge);
        write_json(
            &self.path,
            &Record {
                credentials,
                challenge,
            },
        )
        .map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.remove().map_err(store_error)
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(Some(CredentialRefreshGuard::new(
            self.lock().await.map_err(store_error)?,
        )))
    }
}

fn store_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

pub async fn login(
    store: &Store,
    name: &str,
    resource: &str,
    settings: Option<&McpOAuth>,
    challenge: Option<String>,
) -> Result<()> {
    let mut manager = manager(resource).await?;
    let discovery = manager
        .resolve_metadata_from_challenge(challenge.as_deref())
        .await?;
    let issuer = discovery.metadata.issuer.clone();
    manager.set_metadata(discovery.metadata);

    let mut redirect = callback_url(settings)?;
    let host = redirect
        .host_str()
        .context("Callback URL has no host")?
        .trim_matches(['[', ']']);
    let listener = TcpListener::bind((host, redirect.port().unwrap_or(CALLBACK_PORT)))
        .await
        .with_context(|| format!("Could not bind the OAuth callback for {name}"))?;
    redirect
        .set_port(Some(listener.local_addr()?.port()))
        .map_err(|()| anyhow::anyhow!("Invalid callback port"))?;

    let mut request = AuthorizationRequest::new(redirect.as_str())
        .with_initial_scope_selection()
        .with_client_name("Bare");
    if let Some(settings) = settings {
        if let Some(name) = &settings.client_name {
            request = request.with_client_name(name);
        }
        if let Some(id) = &settings.client_id {
            request = request.with_preregistered_client(id);
        }
        if let Some(secret) = &settings.client_secret {
            request = request.with_client_secret(expand_env(secret)?);
        }
        if let Some(url) = &settings.client_metadata_url {
            request = request.with_client_metadata_url(url);
        }
        if let Some(scope) = &settings.scope {
            request = request.with_scopes(scope.split_whitespace());
        }
    }

    // Keep the current sign-in until a new authorization code has been exchanged.
    let session = AuthorizationSession::new(manager, request)
        .await
        .map_err(|(_, error)| error)?;
    let authorization_url = Url::parse(session.get_authorization_url())?;
    let state = authorization_url
        .query_pairs()
        .find_map(|(name, value)| (name == "state").then_some(value.into_owned()))
        .context("OAuth authorization URL has no state")?;
    println!("Finish signing in to {name} in your browser.");
    if open::that_detached(authorization_url.as_str()).is_err() {
        println!("Open this URL on this machine: {authorization_url}");
    }
    let callback = timeout(
        Duration::from_secs(300),
        wait_for_callback(listener, &state, redirect.path()),
    )
    .await
    .context("MCP sign-in timed out")??;
    if let Some(error) = callback.error {
        bail!("MCP sign-in did not complete: {error}");
    }
    let code = callback
        .code
        .context("MCP authorization returned no code")?;
    let token = session
        .handle_callback_with_issuer(&code, &state, callback.issuer.as_deref())
        .await?;
    let (client_id, _) = session.get_credentials().await?;
    let scopes = session.auth_manager.get_current_scopes().await;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();

    let credentials =
        StoredCredentials::new(client_id, Some(token), scopes, Some(now)).with_issuer(issuer);
    let _lock = store.lock().await?;
    write_json(
        &store.path,
        &Record {
            credentials,
            challenge,
        },
    )?;
    println!("Signed in to {name}.");
    Ok(())
}

fn callback_url(settings: Option<&McpOAuth>) -> Result<Url> {
    let port = settings
        .and_then(|settings| settings.callback_port)
        .unwrap_or(CALLBACK_PORT);
    let mut url = match settings.and_then(|settings| settings.callback_url.as_deref()) {
        Some(url) => Url::parse(url)?,
        None => Url::parse(&format!("http://127.0.0.1:{port}/callback"))?,
    };
    ensure!(
        url.scheme() == "http"
            && is_loopback(&url)
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "MCP callback URL must be an HTTP loopback URL without credentials, query, or fragment"
    );
    if url.port().is_none() {
        url.set_port(Some(port))
            .map_err(|()| anyhow::anyhow!("Invalid callback port"))?;
    }
    Ok(url)
}

async fn manager(resource: &str) -> Result<AuthorizationManager> {
    if is_loopback(&Url::parse(resource)?) {
        Ok(AuthorizationManager::new_allowing_private_addresses(resource).await?)
    } else {
        Ok(AuthorizationManager::new(resource).await?)
    }
}
