//! OAuth authorization support for HTTP (streamable) MCP servers.
//!
//! MCP's authorization spec is an OAuth 2.1 authorization-code flow with PKCE
//! and discovery (RFC 9728 protected-resource metadata → RFC 8414
//! authorization-server metadata). A server that requires it answers the
//! `initialize` request with `401` and a `WWW-Authenticate` challenge; the
//! client then discovers the authorization server, runs a browser consent
//! flow, and reconnects with a bearer token.
//!
//! This module keeps the pieces that a client needs but that are not baked
//! into the transport:
//!
//! * [`FileCredentialStore`] — persists one server's tokens to disk so the
//!   interactive login survives restarts (implements rmcp's
//!   [`CredentialStore`]).
//! * [`OAuthAuthorizer`] — the embedder-provided seam that presents the
//!   authorization URL to the user (open a browser) and returns the redirect
//!   callback parameters.
//!
//! The interactive login itself lives in [`crate::client`]; token *reuse* is
//! non-interactive and happens transparently when connecting.

use async_trait::async_trait;
use rmcp::transport::auth::{AuthError, CredentialStore, StoredCredentials};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The error a connect attempt fails with when the server demands OAuth
/// authorization we do not (yet) have. Distinct and downcastable so an
/// embedder can tell "you must authenticate" apart from a generic connection
/// failure and offer an *Authenticate* action instead of just a retry.
///
/// It carries the server's `WWW-Authenticate` challenge, which seeds OAuth
/// discovery in the interactive flow ([`crate::client::authenticate_http_server`]).
#[derive(Debug, Clone, thiserror::Error)]
#[error("MCP server '{server}' requires OAuth authorization")]
pub struct AuthorizationRequired {
    /// The configured server name.
    pub server: String,
    /// The raw `WWW-Authenticate` header from the server's 401/403.
    pub challenge: String,
}

/// A [`CredentialStore`] that persists a single MCP server's OAuth tokens to a
/// JSON file. Each server gets its own file (the embedder picks the path,
/// typically `<config_dir>/mcp-oauth/<server>.json`), so one store instance
/// backs exactly one server's credentials.
///
/// Writes replace the file in one step ([`atomic_file::write_private`]); the
/// file is readable only by its owner (`0600` on Unix), since it holds
/// bearer and refresh tokens. A symlinked file stays a symlink.
#[derive(Debug, Clone)]
pub struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    /// Back this store with the file at `path`. The file and its parent
    /// directory are created lazily on the first `save`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file this store reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn store_err(context: &str, error: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(format!("{context}: {error}"))
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(store_err(
                    &format!("reading {}", self.path.display()),
                    error,
                ));
            }
        };
        let credentials = serde_json::from_slice(&bytes)
            .map_err(|error| store_err(&format!("parsing {}", self.path.display()), error))?;
        Ok(Some(credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(&credentials)
            .map_err(|error| store_err("serializing credentials", error))?;
        atomic_file::write_private(&self.path, &json)
            .map_err(|error| store_err(&format!("writing {}", self.path.display()), error))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(store_err(
                &format!("removing {}", self.path.display()),
                error,
            )),
        }
    }
}

/// Adapts a shared `Arc<dyn CredentialStore>` into an owned [`CredentialStore`]
/// value. rmcp's `AuthorizationManager::set_credential_store` takes the store
/// *by value*, but we want to hand the same underlying store to both the
/// non-interactive reuse path and the interactive login — so we share one
/// behind an `Arc` and clone this cheap adapter into each manager.
#[derive(Clone)]
pub struct SharedCredentialStore(pub Arc<dyn CredentialStore>);

impl std::fmt::Debug for SharedCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedCredentialStore")
    }
}

#[async_trait]
impl CredentialStore for SharedCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.0.load().await
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.0.save(credentials).await
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.0.clear().await
    }
}

/// The embedder's hook for a login that expired while a connection was in use:
/// the server rejected the stored token and refreshing it failed. The
/// connection asks once, then reconnects with whatever the credential store
/// holds afterwards and retries the call.
///
/// An implementation typically runs the interactive login again (see
/// [`crate::client::authenticate_http_server`]), or declines with an error
/// that explains how to log in by hand; that error becomes the tool error.
#[async_trait]
pub trait Reauthorizer: Send + Sync {
    /// Obtain fresh tokens for `server`; resolve once they are stored.
    async fn reauthorize(&self, server: &str) -> anyhow::Result<()>;
}

/// The parameters an authorization server returns to the OAuth redirect URI
/// after the user consents.
#[derive(Debug, Clone)]
pub struct AuthorizationOutcome {
    /// The authorization code to exchange for tokens.
    pub code: String,
    /// The CSRF `state` value the server echoed back.
    pub state: String,
    /// The optional RFC 9207 `iss` (issuer) parameter, validated when present.
    pub issuer: Option<String>,
}

/// The embedder-provided half of the interactive OAuth flow: present the
/// authorization URL to the user (typically by opening a browser and running
/// a loopback redirect server) and return the callback parameters.
///
/// The MCP client crate drives discovery, PKCE, token exchange and reconnect;
/// it only needs the embedder to handle the human-facing browser round-trip,
/// which is why this is a seam rather than baked in.
#[async_trait]
pub trait OAuthAuthorizer: Send + Sync {
    /// The redirect URI the authorization server should send the user back to
    /// (e.g. `http://127.0.0.1:8117/callback`). Must match what the loopback
    /// server in [`Self::authorize`] listens on.
    fn redirect_uri(&self) -> String;

    /// Present `authorization_url` to the user and resolve once the redirect
    /// callback has been received.
    async fn authorize(&self, authorization_url: String) -> anyhow::Result<AuthorizationOutcome>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::auth::StoredCredentials;

    fn sample_credentials() -> StoredCredentials {
        StoredCredentials::new(
            "client-123".to_string(),
            None,
            vec!["mcp:read".to_string()],
            Some(1_700_000_000),
        )
        .with_issuer(Some("https://issuer.example.com".to_string()))
    }

    #[tokio::test]
    async fn load_returns_none_when_file_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("nested/server.json"));
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn save_then_load_round_trips_and_creates_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("mcp-oauth/sap.json"));
        store.save(sample_credentials()).await.unwrap();

        let loaded = store.load().await.unwrap().expect("credentials present");
        assert_eq!(loaded.client_id, "client-123");
        assert_eq!(loaded.granted_scopes, vec!["mcp:read".to_string()]);
        assert_eq!(loaded.issuer.as_deref(), Some("https://issuer.example.com"));
    }

    #[tokio::test]
    async fn clear_removes_the_file_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("server.json"));
        store.save(sample_credentials()).await.unwrap();
        assert!(store.path().exists());

        store.clear().await.unwrap();
        assert!(!store.path().exists());
        // Clearing an absent file is a no-op, not an error.
        store.clear().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saving_through_a_symlink_keeps_the_link_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles/server.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        let link = dir.path().join("server.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let store = FileCredentialStore::new(&link);

        store.save(sample_credentials()).await.unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("client-123")
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        assert_eq!(
            std::fs::read_dir(target.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_file_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("server.json"));
        store.save(sample_credentials()).await.unwrap();

        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "group/other bits must be clear: {mode:o}");
    }
}
