//! OAuth 2.0 credential storage, client wiring, and loopback login flow for
//! remote HTTP MCP servers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthClient, AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession,
    CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Optional OAuth settings declared for a remote HTTP MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
}

/// Login timeout waiting for the browser redirect back to loopback.
const LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Per-connection deadline so an idle preconnect cannot stall the redirect.
const CONN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Upper bound on an incoming loopback callback HTTP request header.
const CALLBACK_LIMIT: usize = 16 * 1024;

/// Credential file path scoped by both server name and normalized URL digest
/// so repointing a server at a new URL never sends old tokens to it.
fn credential_path(dir: &Path, server: &str, url: &str) -> PathBuf {
    let stem = tool::state::file_stem(server);
    let digest = format!("{:x}", Sha256::digest(url.trim_end_matches('/').as_bytes()));
    dir.join(format!("{stem}-{}.json", &digest[..16]))
}

fn lock_path(cred_path: &Path) -> PathBuf {
    let mut path = cred_path.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

/// Whether persisted OAuth credentials exist for `(server, url)`.
pub fn has_credentials(dir: &Path, server: &str, url: &str) -> bool {
    credential_path(dir, server, url).is_file()
}

fn open_lock(lock: &Path) -> Result<std::fs::File, AuthError> {
    if let Some(parent) = lock.parent() {
        ensure_private_dir(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(lock)
        .map_err(|e| AuthError::CredentialStoreError(format!("open oauth lock failed: {e}")))?;
    Ok(file)
}

/// Delete persisted OAuth credentials for `(server, url)`.
/// Returns `Ok(true)` if a file was removed.
pub fn logout(dir: &Path, server: &str, url: &str) -> Result<bool, String> {
    let path = credential_path(dir, server, url);
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(false);
    }
    // Never block the caller on an in-flight network refresh.
    let lock = open_lock(&lock_path(&path)).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|e| format!("cannot lock OAuth credentials, retry logout: {e}"))?;
    match std::fs::remove_file(&path) {
        Ok(()) => {
            tool::state::sync_parent(&path)
                .map_err(|e| format!("failed to sync oauth dir: {e}"))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed to remove {}: {e}", path.display())),
    }
}

/// Build a reqwest client matching rmcp's no-redirect default so custom auth
/// headers never follow redirects to another host.
pub fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

/// Wrap `reqwest::Client` with an `AuthClient` backed by `dir`.
pub async fn build_auth_client(
    dir: &Path,
    server: &str,
    url: &str,
) -> Result<AuthClient<reqwest::Client>, String> {
    check_endpoint_url(url)?;
    let client = http_client()?;
    let mut manager = AuthorizationManager::new(url)
        .await
        .map_err(|e| format!("oauth init failed: {e}"))?;
    manager.set_credential_store(FileCredentialStore::new(credential_path(dir, server, url)));
    let _ = manager
        .initialize_from_store()
        .await
        .map_err(|e| format!("oauth credential load failed: {e}"))?;
    Ok(AuthClient::new(client, manager))
}

/// Reject non-HTTPS OAuth endpoints except loopback HTTP for local testing.
fn check_endpoint_url(raw: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw).map_err(|e| format!("invalid MCP URL `{raw}`: {e}"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or_default();
            if matches!(host, "127.0.0.1" | "::1" | "[::1]" | "localhost") {
                Ok(())
            } else {
                Err(format!(
                    "OAuth requires https:// (or loopback http://), got `{raw}`"
                ))
            }
        }
        other => Err(format!("unsupported URL scheme `{other}` for OAuth")),
    }
}

/// Perform interactive OAuth 2.0 authorization-code login with PKCE using an
/// ephemeral loopback callback listener. Calls `on_url` as soon as the
/// authorization URL is ready so the host can display or open it.
pub async fn login(
    dir: &Path,
    server: &str,
    url: &str,
    config: &OAuthConfig,
    challenge: Option<&str>,
    on_url: impl FnOnce(&str) + Send,
) -> Result<(), String> {
    check_endpoint_url(url)?;
    if config.client_secret.is_some() && config.client_id.is_none() {
        return Err("OAuth `client_secret` is set but `client_id` resolved to empty/unset".into());
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind loopback OAuth callback: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to read callback port: {e}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let mut manager = AuthorizationManager::new(url)
        .await
        .map_err(|e| format!("oauth init failed: {e}"))?;
    let store = FileCredentialStore::new(credential_path(dir, server, url));
    manager.set_credential_store(store);

    let mut request = AuthorizationRequest::new(&redirect_uri).with_client_name("pi");
    if !config.scopes.is_empty() {
        request = request.with_scopes(config.scopes.iter().cloned());
    }
    if let Some(client_id) = &config.client_id {
        request = request.with_preregistered_client(client_id.clone());
    }
    if let Some(client_secret) = &config.client_secret {
        request = request.with_client_secret(client_secret.clone());
    }
    if let Some(challenge) = challenge {
        request = request.with_challenge(challenge.to_string());
    }

    let resolution = if let Some(challenge) = challenge {
        manager
            .resolve_metadata_from_challenge(Some(challenge))
            .await
            .map_err(|e| format!("oauth discovery failed: {e}"))?
    } else {
        manager
            .resolve_metadata()
            .await
            .map_err(|e| format!("oauth discovery failed: {e}"))?
    };
    check_endpoint_url(&resolution.metadata.authorization_endpoint)?;
    check_endpoint_url(&resolution.metadata.token_endpoint)?;
    if let Some(reg) = &resolution.metadata.registration_endpoint {
        check_endpoint_url(reg)?;
    }
    manager.set_metadata(resolution.metadata);

    let session = AuthorizationSession::new(manager, request)
        .await
        .map_err(|(_, e)| format!("oauth authorization setup failed: {e}"))?;
    let auth_url = session.get_authorization_url().to_string();
    check_endpoint_url(&auth_url)?;
    on_url(&auth_url);

    let callback_target = tokio::time::timeout(LOGIN_TIMEOUT, accept_callback(&listener))
        .await
        .map_err(|_| format!("OAuth login timed out after {}s", LOGIN_TIMEOUT.as_secs()))??;
    let callback_url = format!("http://127.0.0.1:{port}{callback_target}");
    session
        .handle_callback_url(&callback_url)
        .await
        .map_err(|e| format!("oauth token exchange failed: {e}"))?;
    Ok(())
}

async fn accept_callback(listener: &TcpListener) -> Result<String, String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("oauth callback accept failed: {e}"))?;
        let mut buf = vec![0u8; CALLBACK_LIMIT];
        let mut filled = 0usize;
        let read_res = tokio::time::timeout(CONN_TIMEOUT, async {
            loop {
                if filled >= CALLBACK_LIMIT {
                    return Err("OAuth callback request exceeded size limit".to_string());
                }
                let n = stream
                    .read(&mut buf[filled..])
                    .await
                    .map_err(|e| format!("oauth callback read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                filled += n;
                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Ok::<(), String>(())
        })
        .await;
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(why)) => {
                let _ = write_http(&mut stream, "431 Request Header Fields Too Large", &why).await;
                continue;
            }
            Err(_) => continue,
        }
        if filled == 0 {
            // Browser speculative preconnect closed without sending a request.
            continue;
        }
        let head = String::from_utf8_lossy(&buf[..filled]);
        let first_line = head.lines().next().unwrap_or_default();
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let valid_path = target == "/callback" || target.starts_with("/callback?");
        if method != "GET" || !valid_path {
            let _ = write_http(&mut stream, "404 Not Found", "Not found.").await;
            continue;
        }
        let has_error = target
            .split_once('?')
            .is_some_and(|(_, q)| q.split('&').any(|pair| pair.starts_with("error=")));
        if has_error {
            let _ = write_http(
                &mut stream,
                "400 Bad Request",
                "Authorization failed or was declined. Return to pi for details.",
            )
            .await;
        } else {
            let _ = write_http(
                &mut stream,
                "200 OK",
                "Authorization received. You may close this window and return to pi.",
            )
            .await;
        }
        return Ok(target.to_string());
    }
}

async fn write_http(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    message: &str,
) -> std::io::Result<()> {
    let body = format!("<!doctype html><html><body><p>{message}</p></body></html>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

fn ensure_private_dir(parent: &Path) -> Result<(), AuthError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|e| AuthError::CredentialStoreError(format!("create oauth dir failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| AuthError::CredentialStoreError(format!("chmod oauth dir failed: {e}")))?;
    }
    Ok(())
}

/// Private file-backed `CredentialStore` (mode 0600) with advisory file lock
/// coordination for token refreshes across processes and instances.
#[derive(Clone)]
struct FileCredentialStore {
    path: Arc<PathBuf>,
}

impl FileCredentialStore {
    fn new(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
        }
    }
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match std::fs::read(&*path) {
            Ok(bytes) => {
                let creds = serde_json::from_slice::<StoredCredentials>(&bytes).map_err(|e| {
                    AuthError::CredentialStoreError(format!("invalid oauth credentials: {e}"))
                })?;
                Ok(Some(creds))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AuthError::CredentialStoreError(format!(
                "read oauth credentials failed: {e}"
            ))),
        })
        .await
        .map_err(|e| AuthError::CredentialStoreError(format!("credential load task failed: {e}")))?
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                ensure_private_dir(parent)?;
            }
            let bytes = serde_json::to_vec(&credentials).map_err(|e| {
                AuthError::CredentialStoreError(format!("serialize oauth credentials failed: {e}"))
            })?;
            tool::state::write_private(&path, &bytes).map_err(|e| {
                AuthError::CredentialStoreError(format!("write oauth credentials failed: {e}"))
            })
        })
        .await
        .map_err(|e| AuthError::CredentialStoreError(format!("credential save task failed: {e}")))?
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match std::fs::remove_file(&*path) {
            Ok(()) => tool::state::sync_parent(&path).map_err(|e| {
                AuthError::CredentialStoreError(format!("sync oauth dir failed: {e}"))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AuthError::CredentialStoreError(format!(
                "remove oauth credentials failed: {e}"
            ))),
        })
        .await
        .map_err(|e| {
            AuthError::CredentialStoreError(format!("credential clear task failed: {e}"))
        })?
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let lock = lock_path(&self.path);
        let file = tokio::task::spawn_blocking(move || {
            let file = open_lock(&lock)?;
            file.lock().map_err(|e| {
                AuthError::CredentialStoreError(format!("lock oauth credentials failed: {e}"))
            })?;
            Ok::<_, AuthError>(file)
        })
        .await
        .map_err(|e| AuthError::CredentialStoreError(format!("oauth lock task failed: {e}")))??;
        Ok(Some(CredentialRefreshGuard::new(file)))
    }
}
