#![expect(
    clippy::missing_errors_doc,
    reason = "Internal workspace APIs; repository policy excludes documentation"
)]
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const CALLBACK: &str = "/auth/callback";

#[derive(Deserialize, Serialize)]
struct Registration {
    client_id: String,
    subject: String,
    id_token: String,
    access_token: String,
    refresh_token: String,
    expires_at: u64,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    scope: Option<String>,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Identity {
    sub: String,
    nonce: String,
    iss: String,
    exp: u64,
    iat: u64,
    aud: serde_json::Value,
    azp: Option<String>,
    nbf: Option<u64>,
}

#[derive(Default, Deserialize)]
pub struct Callback {
    pub code: Option<String>,
    client_id: Option<String>,
    pub error: Option<String>,
    pub issuer: Option<String>,
    state: Option<String>,
}

pub struct Auth {
    root: PathBuf,
    http: Client,
}

impl Auth {
    pub fn new(root: &Path) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            root: root.to_owned(),
            http,
        })
    }

    pub fn check(&self) -> Result<()> {
        self.registration().map(|_| ())
    }

    pub async fn access_token(&self) -> Result<String> {
        let record = self.registration()?;
        if record.expires_at > now() + 120 {
            return Ok(record.access_token);
        }

        // Refresh tokens rotate. Check the credential again after taking the lock.
        let _lock = self.lock().await?;
        let mut record = self.registration()?;
        if record.expires_at > now() + 120 {
            return Ok(record.access_token);
        }

        let tokens = self
            .exchange(&[
                ("grant_type", "refresh_token"),
                ("client_id", &record.client_id),
                ("refresh_token", &record.refresh_token),
                ("resource", RESOURCE),
            ])
            .await
            .context("Could not renew ChatGPT access; run `bare login` if the grant has expired")?;

        record.access_token = tokens.access_token;
        if let Some(refresh_token) = tokens.refresh_token {
            record.refresh_token = refresh_token;
        }
        record.expires_at = now() + tokens.expires_in;
        write_json(&self.path(), &record)?;
        Ok(record.access_token)
    }

    async fn registration_host(&self) -> Result<(Option<Registration>, String)> {
        let _lock = self.lock().await?;
        let existing = self.existing()?;
        let path = self.root.join("host.json");
        let host_id = if path.exists() {
            read_json(&path)?
        } else {
            let host_id = format!("urn:uuid:{}", Uuid::new_v4());
            write_json(&path, &host_id)?;
            host_id
        };
        Ok((existing, host_id))
    }

    async fn authorize(authorize: &Url, listener: TcpListener) -> Result<(String, Option<String>)> {
        let state = pkce_state(authorize)?;
        println!("Finish signing in to ChatGPT in your browser.");
        open::that_detached(authorize.as_str())
            .context("Could not launch the browser for sign-in")?;
        let callback = timeout(
            Duration::from_secs(300),
            wait_for_callback(listener, &state, CALLBACK),
        )
        .await
        .context("ChatGPT sign-in timed out")??;
        if let Some(error) = callback.error {
            bail!("ChatGPT sign-in did not complete: {error}");
        }
        let code = callback
            .code
            .context("ChatGPT did not return an authorization code")?;
        Ok((code, callback.client_id))
    }

    pub async fn login(&self) -> Result<()> {
        let (existing, host_id) = self.registration_host().await?;
        let client_id = existing
            .as_ref()
            .map_or(DYNAMIC_CLIENT, |record| record.client_id.as_str());
        let listener = match TcpListener::bind(("127.0.0.1", 1455)).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
        };
        let redirect = format!(
            "http://127.0.0.1:{}{CALLBACK}",
            listener.local_addr()?.port()
        );
        let state = random_value()?;
        let nonce = random_value()?;
        let verifier = random_value()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

        let mut authorize = Url::parse(&format!("{ISSUER}/api/accounts/authorize"))?;
        authorize.query_pairs_mut().extend_pairs([
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("ext_agent_host_id", &host_id),
        ]);
        if let Some(record) = &existing {
            authorize
                .query_pairs_mut()
                .append_pair("id_token_hint", &record.id_token);
        } else {
            authorize
                .query_pairs_mut()
                .append_pair("agent_name_hint", "Bare");
        }

        let (code, issued_id) = Self::authorize(&authorize, listener).await?;
        let issued = match existing.as_ref() {
            Some(_) => {
                ensure!(
                    issued_id.as_deref().is_none_or(|id| id == client_id),
                    "ChatGPT returned a different client ID"
                );
                client_id.to_owned()
            }
            None => issued_id
                .filter(|id| !id.is_empty() && id != DYNAMIC_CLIENT)
                .context("ChatGPT did not issue a client ID for Bare")?,
        };
        let tokens = self
            .exchange(&[
                ("grant_type", "authorization_code"),
                ("client_id", &issued),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect),
                ("resource", RESOURCE),
            ])
            .await?;
        let id_token = tokens
            .id_token
            .context("ChatGPT did not return an ID token")?;
        let identity = self.identity(&id_token, &issued, &nonce).await?;
        if let Some(record) = &existing {
            ensure!(
                identity.sub == record.subject,
                "Signed in to a different ChatGPT account"
            );
        }

        let record = Registration {
            client_id: issued,
            subject: identity.sub,
            id_token,
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .context("ChatGPT did not return a refresh token")?,
            expires_at: now() + tokens.expires_in,
        };
        let _lock = self.lock().await?;
        write_json(&self.path(), &record)?;
        println!("Signed in to ChatGPT.");
        Ok(())
    }

    fn path(&self) -> PathBuf {
        self.root.join("auth.json")
    }

    fn existing(&self) -> Result<Option<Registration>> {
        let path = self.path();
        path.exists().then(|| read_json(&path)).transpose()
    }

    fn registration(&self) -> Result<Registration> {
        self.existing()?
            .context("Not signed in. Run `bare login` first.")
    }

    async fn lock(&self) -> Result<File> {
        lock_credentials(
            &self.root.join("auth.lock"),
            Duration::from_secs(30),
            "ChatGPT",
        )
        .await
    }

    async fn exchange(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let response = self
            .http
            .post(format!("{ISSUER}/api/accounts/oauth/token"))
            .form(form)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            // OAuth messages can contain credentials. Report only the status and error code.
            let response: serde_json::Value = response.json().await.unwrap_or_default();
            let code = response["error"]
                .as_str()
                .or_else(|| response["error"]["code"].as_str());
            bail!(
                "ChatGPT token exchange failed ({status}, {})",
                code.unwrap_or("no error code")
            );
        }
        let tokens: Tokens = response.json().await?;
        if let Some(scope) = &tokens.scope {
            ensure!(
                scope
                    .split_whitespace()
                    .any(|scope| scope == "chatgpt.tokens.use.direct"),
                "ChatGPT did not grant access to plan usage"
            );
        }
        Ok(tokens)
    }

    async fn identity(&self, token: &str, client_id: &str, nonce: &str) -> Result<Identity> {
        let header = decode_header(token).context("Invalid ChatGPT ID token")?;
        let keys: JwkSet = self
            .http
            .get(format!("{ISSUER}/.well-known/jwks.json"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let key = header
            .kid
            .as_deref()
            .and_then(|id| keys.find(id))
            .context("No signing key for the ChatGPT ID token")?;
        let key = DecodingKey::from_jwk(key)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);

        let identity = decode::<Identity>(token, &key, &validation)
            .context("Could not verify ChatGPT identity")?
            .claims;
        let time = now();
        ensure!(
            identity.iss == ISSUER
                && identity.exp > time
                && identity.iat <= time + 60
                && identity.nbf.is_none_or(|n| n <= time + 60),
            "Invalid issuer or ID token lifetime"
        );
        ensure!(
            (identity.aud == client_id || identity.aud == serde_json::json!([client_id]))
                && identity.azp.as_deref().is_none_or(|a| a == client_id),
            "Unexpected ID token audience"
        );
        ensure!(
            identity.nonce == nonce,
            "ChatGPT ID token did not match this sign-in"
        );
        ensure!(
            !identity.sub.is_empty(),
            "ChatGPT ID token did not identify an account"
        );
        Ok(identity)
    }
}

pub async fn lock_credentials(path: &Path, wait: Duration, provider: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    timeout(wait, async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(100)).await,
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .with_context(|| format!("Another process is using the {provider} credentials"))?
    .with_context(|| format!("Could not lock {provider} credentials"))
}

// ChatGPT constructs its own verifier; rmcp owns the verifier for MCP.
// Check both browser requests before accepting a callback.
pub fn pkce_state(url: &Url) -> Result<String> {
    let mut state = None;
    let mut challenge = false;
    let mut s256 = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "state" if !value.is_empty() => state = Some(value.into_owned()),
            "code_challenge" => challenge = value.len() == 43,
            "code_challenge_method" => s256 = value == "S256",
            _ => {}
        }
    }
    ensure!(challenge && s256, "OAuth requires PKCE with S256");
    state.context("OAuth authorization URL has no state")
}

pub async fn wait_for_callback(listener: TcpListener, state: &str, path: &str) -> Result<Callback> {
    loop {
        let (stream, _) = listener.accept().await?;
        if let Ok(Ok(Some(callback))) =
            timeout(Duration::from_secs(3), handle_callback(stream, state, path)).await
        {
            return Ok(callback);
        }
    }
}

async fn handle_callback(
    mut stream: TcpStream,
    state: &str,
    path: &str,
) -> Result<Option<Callback>> {
    let mut reader = BufReader::new((&mut stream).take(32 * 1024));
    let mut request = String::new();
    reader.read_line(&mut request).await?;

    let target = request
        .strip_prefix("GET ")
        .and_then(|request| request.split_whitespace().next());
    let mut callback = Callback::default();
    if let Some(target) = target.filter(|target| target.starts_with('/')) {
        let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
        if url.path() == path {
            for (key, value) in url.query_pairs() {
                match key.as_ref() {
                    "state" => callback.state = Some(value.into_owned()),
                    "code" => callback.code = Some(value.into_owned()),
                    "client_id" => callback.client_id = Some(value.into_owned()),
                    "iss" => callback.issuer = Some(value.into_owned()),
                    "error" => callback.error = Some(value.into_owned()),
                    _ => {}
                }
            }
        }
    }

    let matches = callback.state.as_deref() == Some(state);
    let (status, body) = if matches {
        (
            "200 OK",
            "Return to the terminal to check the result of your Bare sign-in.",
        )
    } else {
        (
            "400 Bad Request",
            "This request did not match the Bare sign-in.",
        )
    };
    let mut header = String::new();
    loop {
        header.clear();
        if reader.read_line(&mut header).await? == 0 || header == "\r\n" {
            break;
        }
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    Ok(matches.then_some(callback))
}

fn random_value() -> Result<String> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
use std::io::{BufWriter, Write as _};
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("Could not read {}", path.display()))?;
    serde_json::from_reader(std::io::BufReader::new(file))
        .with_context(|| format!("Invalid JSON in {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    stage_json(path, value)?.persist(path)?;
    Ok(())
}

pub fn stage_json(path: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().context("File has no parent directory")?;
    // NamedTempFile creates the replacement with mode 0600 on Unix.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    serde_json::to_writer_pretty(&mut writer, value)?;
    writeln!(writer)?;
    writer.flush()?;
    drop(writer);
    Ok(file)
}
