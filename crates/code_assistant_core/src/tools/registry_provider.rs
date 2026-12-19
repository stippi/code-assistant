//! A [`ToolRegistryProvider`] that rebuilds code-assistant's tool registry
//! from the current on-disk configuration (`tools.json` + `mcp-servers.json`)
//! and, for the requested project, its trusted `.mcp.json`.
//!
//! The session manager consults this at the start of every agent run, so
//! configuration edits — e.g. adding an MCP server via the settings page —
//! take effect on the next run without restarting the process. Registries are
//! cached **per project** (keyed by the directory whose `.mcp.json` is
//! included; `None` for the global-only registry), so sessions running in
//! different projects at the same time each keep their own registry: starting
//! a run in one project does not invalidate — or relaunch the servers of —
//! another.
//!
//! Lifetimes are ownership-driven, not managed by explicit eviction. The
//! cache holds only `Weak` references: a registry stays alive exactly as long
//! as something uses it (a session instance between runs, an in-flight run),
//! and each registry holds its MCP connections via `Arc` inside its tools.
//! The connection pool is likewise `Weak`-keyed by server identity (name +
//! transport), so servers shared between builds — typically the global set —
//! are reused while any registry references them, and a server's child
//! process terminates (connection drop) once the last registry using it is
//! gone. No connection a live run holds is ever shut down under it — except
//! by an explicit [restart](McpServerControl::restart).
//!
//! Each project's registry is built under its own lock, so a slow server in
//! one project does not hold up another project's run start; a server two
//! builds share connects once.
//!
//! Every server's pooled connection, health and login state live in one
//! `ServerStates` (`tools::mcp_server_state`); changes are published as app-scoped
//! [`UiEvent::McpServerStatusChanged`](crate::ui::ui_events::UiEvent::McpServerStatusChanged)
//! events.
//!
//! A server whose login expired is connected for every session alike, but
//! its login is renewed through the browser only once a session that has the
//! server switched on asks for a registry — never for the pre-warm, never for
//! a session that switched it off, and never by a build itself. A completed
//! login makes the cached registries stale; a silent token refresh does not.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tokio::sync::Mutex;

use crate::session::event_stream::EventStream;
use crate::session::manager::{McpServerControl, RegistryRequest, ToolRegistryProvider};
use crate::tools::FrontendTools;
use crate::tools::config::ToolsConfig;
use crate::tools::core::ToolRegistry;
use crate::tools::mcp_auth::{LoginConsent, LoginRequests};
use crate::tools::mcp_server_state::{ServerKey, ServerStates};
use crate::ui::ui_events::McpServerHealth;
use anyhow::Result;
use async_trait::async_trait;
use futures::future::BoxFuture;
use mcp_client::{ConnectionProvider, McpServerConfig, McpServerConnection, Reauthorizer};

/// Cache key: the directory whose `.mcp.json` the registry includes, `None`
/// for the global-only registry. Requests without (trusted) local MCP
/// normalize to `None`, so all such sessions share one registry regardless of
/// their project.
type CacheKey = Option<PathBuf>;

struct Cached {
    fingerprint: String,
    /// The [`ServerStates::generation`] it was built in.
    generation: u64,
    /// Weak: the cache never keeps a registry (or its MCP connections) alive
    /// on its own — sessions and in-flight runs do, via their `Arc`s.
    registry: Weak<ToolRegistry>,
}

/// Starts renewing the login of a server whose connect or listing found it
/// expired, returning how that ends; `None` when it is not renewed (never
/// logged in, or automatic renewal is off).
type RenewAfterConnect =
    Box<dyn Fn(&str, &McpServerConfig) -> Option<BoxFuture<'static, Result<()>>> + Send + Sync>;

/// The [`Reauthorizer`] of a new connection to a server.
type MakeReauthorizer = Box<dyn Fn(&McpServerConfig) -> Arc<dyn Reauthorizer> + Send + Sync>;

/// How expired logins are renewed; tests replace it, as no browser may open
/// there.
struct LoginRenewal {
    after_connect: RenewAfterConnect,
    /// Renews a login that expires while a connection is in use.
    during_calls: MakeReauthorizer,
}

/// Rebuilds the tool registry from disk on demand, caching per project by a
/// fingerprint of the tool-relevant configuration files, and pooling MCP
/// connections across builds.
pub struct ConfigToolRegistry {
    /// Per project, the registry built last; each behind its own lock,
    /// held while that project's registry is built.
    cached: std::sync::Mutex<HashMap<CacheKey, Arc<Mutex<Option<Cached>>>>>,
    /// Every MCP server's pooled connection, health and login state.
    servers: Arc<ServerStates>,
    renewal: LoginRenewal,
    /// Where automatic renewals ask the user first; only for a frontend that
    /// can answer (see [`Self::new_interactive`]).
    login_requests: Option<Arc<LoginRequests>>,
    /// What the frontend can do; decides the
    /// [frontend-dependent tools](crate::tools::register_frontend_tools).
    frontend: FrontendTools,
}

impl ConfigToolRegistry {
    pub fn new() -> Arc<Self> {
        Self::build(FrontendTools::default())
    }

    /// Like [`new`](Self::new), but the registries also offer the
    /// [interactive tools](crate::tools::register_interactive_tools) — for
    /// frontends that render them (GPUI).
    pub fn new_interactive() -> Arc<Self> {
        Self::build(FrontendTools {
            interactive: true,
            ..FrontendTools::default()
        })
    }

    /// Like [`new`](Self::new), for a frontend whose turns start only on
    /// its client's prompt (ACP): `spawn_agent` without `background`.
    pub fn new_prompt_driven() -> Arc<Self> {
        Self::build(FrontendTools {
            prompt_driven: true,
            ..FrontendTools::default()
        })
    }

    fn build(frontend: FrontendTools) -> Arc<Self> {
        // Only a frontend that renders the question can answer it.
        let login_requests = frontend
            .interactive
            .then(|| Arc::new(LoginRequests::default()));
        let consent = login_requests
            .clone()
            .map(|requests| requests as Arc<dyn LoginConsent>);
        let consent_during_calls = consent.clone();
        let renewal = LoginRenewal {
            after_connect: Box::new(move |name, config| {
                crate::tools::mcp_auth::renew_expired_login(name, config, consent.clone())
            }),
            during_calls: Box::new(move |config| {
                Arc::new(crate::tools::mcp_auth::AutoReauthorizer::new(
                    config.clone(),
                    consent_during_calls.clone(),
                ))
            }),
        };
        Self::assemble(frontend, login_requests, renewal)
    }

    #[cfg(test)]
    fn with_login_renewal(interactive: bool, renewal: LoginRenewal) -> Arc<Self> {
        let frontend = FrontendTools {
            interactive,
            ..FrontendTools::default()
        };
        Self::assemble(frontend, None, renewal)
    }

    fn assemble(
        frontend: FrontendTools,
        login_requests: Option<Arc<LoginRequests>>,
        renewal: LoginRenewal,
    ) -> Arc<Self> {
        Arc::new(Self {
            cached: Default::default(),
            servers: Arc::default(),
            renewal,
            login_requests,
            frontend,
        })
    }

    /// Publish server status changes to `events`.
    pub fn set_event_stream(&self, events: EventStream) {
        if let Some(requests) = &self.login_requests {
            requests.set_event_stream(events.clone());
        }
        self.servers.set_event_stream(events);
    }

    /// The handle for
    /// [`SessionManager::set_mcp_server_control`](crate::session::manager::SessionManager::set_mcp_server_control).
    pub fn as_mcp_server_control(self: &Arc<Self>) -> Arc<dyn McpServerControl> {
        self.clone()
    }

    /// The registry for the global configuration only (no project-local
    /// `.mcp.json`). Used for the process-startup pre-warm before any session
    /// has selected a project.
    pub async fn current(&self) -> Arc<ToolRegistry> {
        self.current_for(RegistryRequest::default()).await
    }

    /// The registry matching `req` — the cached one for its project, or a
    /// freshly built one when `tools.json`, `mcp-servers.json`, or the
    /// project's `.mcp.json` changed since that project's last build (or when
    /// nothing holds the cached registry any more). Shared MCP servers are
    /// reused from the connection pool.
    ///
    /// Renews the expired logins of the servers the requesting session has
    /// switched on (see [`RegistryRequest::session_disabled_mcp_servers`]).
    pub async fn current_for(&self, req: RegistryRequest) -> Arc<ToolRegistry> {
        let registry = self
            .registry_for(req.include_local_mcp, req.project_dir)
            .await;
        if let Some(disabled) = &req.session_disabled_mcp_servers {
            for (key, config) in self.servers.take_logins_to_renew(disabled) {
                let Some(renewal) = (self.renewal.after_connect)(key.name(), &config) else {
                    continue;
                };
                let servers = self.servers.clone();
                tokio::spawn(async move {
                    match renewal.await {
                        Ok(()) => servers.login_completed(&key),
                        Err(error) => {
                            tracing::warn!(server = key.name(), "Renewing the login: {error:#}");
                            servers.login_failed(&key);
                        }
                    }
                });
            }
        }
        registry
    }

    async fn registry_for(
        &self,
        include_local_mcp: bool,
        project_dir: Option<PathBuf>,
    ) -> Arc<ToolRegistry> {
        let local_mcp_dir: CacheKey = if include_local_mcp { project_dir } else { None };
        self.servers.notice_logins_stored_elsewhere();
        let fingerprint = Self::fingerprint(local_mcp_dir.as_deref());
        // The project's lock is held across the (occasional) rebuild so
        // concurrent callers never build the same registry twice. Other
        // projects build meanwhile; a server they share is connected once
        // (see `get_or_connect`).
        let slot = self
            .cached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(local_mcp_dir.clone())
            .or_default()
            .clone();
        let mut cached = slot.lock().await;
        if let Some(entry) = cached.as_ref()
            && entry.fingerprint == fingerprint
            && entry.generation == self.servers.generation()
            && let Some(registry) = entry.registry.upgrade()
        {
            return registry;
        }
        tracing::info!(
            "Building the tool registry for {}",
            local_mcp_dir
                .as_deref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "the global configuration".to_string())
        );
        // Read before building: a login completing meanwhile makes this
        // build stale too.
        let generation = self.servers.generation();
        let (registry, _) = crate::tools::registry_with_mcp_statuses(
            local_mcp_dir.as_deref(),
            &Build {
                registry: self,
                generation,
            },
            self.frontend,
        )
        .await;
        *cached = Some(Cached {
            fingerprint,
            generation,
            registry: Arc::downgrade(&registry),
        });
        registry
    }

    /// The provider closure for
    /// [`SessionManager::set_tool_registry_provider`](crate::session::manager::SessionManager::set_tool_registry_provider).
    pub fn as_provider(self: &Arc<Self>) -> ToolRegistryProvider {
        let this = self.clone();
        Arc::new(move |req: RegistryRequest| {
            let this = this.clone();
            Box::pin(async move { this.current_for(req).await })
        })
    }

    /// Fingerprint of the registry inputs: the tool-relevant config files
    /// (read raw, so a changed *environment* alone does not trigger a rebuild
    /// — matching process-startup semantics), which OAuth logins are stored,
    /// and, when a local MCP dir is included, that directory and its
    /// `.mcp.json` contents (so editing it re-prompts and rebuilds).
    ///
    /// A login stored by the CLI adds a token file. Token contents and times
    /// are left out: every silent refresh rewrites the file. A login
    /// completed in the app, or stored by the CLI in place of a rejected
    /// one, makes the registries stale through
    /// [`ServerStates::generation`] instead.
    fn fingerprint(local_mcp_dir: Option<&Path>) -> String {
        let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
        let tools = ToolsConfig::config_path().map(read).unwrap_or_default();
        let mcp = read(crate::tools::mcp::mcp_servers_config_path());
        let oauth = crate::tools::mcp::mcp_oauth_fingerprint();
        let (dir, local) = local_mcp_dir
            .map(|dir| (dir.display().to_string(), read(dir.join(".mcp.json"))))
            .unwrap_or_default();
        format!("{tools}\u{0}{mcp}\u{0}{oauth}\u{0}{dir}\u{0}{local}")
    }

    /// The server a session's registry request means by `name`: the global
    /// one, or the project's when its `.mcp.json` is included and defines it.
    fn resolve(name: &str, req: &RegistryRequest) -> Option<(ServerKey, McpServerConfig)> {
        let local_mcp_dir = req.project_dir.as_deref().filter(|_| req.include_local_mcp);
        let config = crate::tools::mcp::resolve_mcp_server(name, local_mcp_dir).ok()?;
        Some((ServerKey::new(name, &config), config))
    }
}

#[async_trait]
impl McpServerControl for ConfigToolRegistry {
    fn login_requests(&self) -> Vec<String> {
        self.login_requests
            .as_ref()
            .map(|requests| requests.servers())
            .unwrap_or_default()
    }

    fn answer_login(&self, name: &str, ok: bool) {
        if let Some(requests) = &self.login_requests {
            requests.answer(name, ok);
        }
    }

    fn statuses(&self) -> BTreeMap<String, McpServerHealth> {
        self.servers.statuses()
    }

    async fn login(&self, name: &str, server: &McpServerConfig) -> Result<()> {
        self.answer_login(name, true);
        let key = ServerKey::new(name, server);
        let result = crate::tools::mcp_auth::login_shared(name, server).await;
        match &result {
            Ok(()) => self.servers.login_completed(&key),
            Err(_) if server.transport.is_http() => self.servers.login_failed(&key),
            Err(_) => {}
        }
        result
    }

    /// Restarts the server `req`'s session means by `name` (see
    /// `resolve`); a server of the same name from another
    /// configuration keeps its connection.
    async fn restart(&self, name: &str, req: RegistryRequest) -> Arc<ToolRegistry> {
        tracing::info!(server = name, "Restarting MCP server");
        let server = Self::resolve(name, &req);
        if let Some((key, config)) = &server {
            self.servers.close(key);
            self.servers.connecting(key, config);
        }
        // Every cached registry may hold the closed connection (or lack the
        // failed server); the next run of any project rebuilds, reusing the
        // other servers from the pool.
        self.servers.invalidate_registries();
        let registry = self.current_for(req).await;
        // Not part of this registry (e.g. switched off in the configuration):
        // nothing is connecting.
        if let Some((key, _)) = &server {
            self.servers.settle_connecting(key);
        }
        registry
    }
}

#[async_trait]
impl ConnectionProvider for ConfigToolRegistry {
    async fn get_or_connect(
        &self,
        name: &str,
        config: &McpServerConfig,
    ) -> Result<Arc<McpServerConnection>> {
        let key = ServerKey::new(name, config);
        // Concurrent builds connect a server once; the second one finds the
        // first one's connection in the pool.
        let connecting = self.servers.connect_lock(&key, config);
        let _connecting = connecting.lock().await;
        if let Some(existing) = self.servers.pooled_connection(&key) {
            return Ok(existing);
        }
        self.servers.connecting(&key, config);
        // HTTP servers get a persistent OAuth credential store so a token
        // obtained via the interactive login is reused silently; stdio servers
        // have no OAuth, so pass none. A missing or expired login fails with
        // `AuthorizationRequired`, which `registered` notes: an expired one is
        // renewed in the background once a session that has the server on
        // asks for a registry (see `current_for`), and the tools appear on the
        // next run; a missing one waits for the user to log in.
        let credentials = config
            .transport
            .is_http()
            .then(|| crate::tools::mcp::mcp_oauth_credential_store(name, config));
        let connection = McpServerConnection::connect(name, config, credentials).await?;
        // A login that expires while the connection is in use is renewed when
        // a tool call hits it; the server's state learns how that went.
        let connection = Arc::new(
            connection.with_reauthorizer(Arc::new(ReportingReauthorizer {
                inner: (self.renewal.during_calls)(config),
                servers: self.servers.clone(),
                key: key.clone(),
            })),
        );
        self.servers.pool(&key, &connection);
        Ok(connection)
    }

    fn registered(
        &self,
        name: &str,
        config: &McpServerConfig,
        outcome: Result<&[String], &anyhow::Error>,
    ) {
        let generation = self.servers.generation();
        self.servers
            .registered(&ServerKey::new(name, config), config, outcome, generation);
    }
}

/// One registry build: connects through the pool, and reports outcomes as of
/// the generation the build started in, so a login completed meanwhile is
/// not taken back by the build's older `AuthorizationRequired`.
struct Build<'a> {
    registry: &'a ConfigToolRegistry,
    generation: u64,
}

#[async_trait]
impl ConnectionProvider for Build<'_> {
    async fn get_or_connect(
        &self,
        name: &str,
        config: &McpServerConfig,
    ) -> Result<Arc<McpServerConnection>> {
        self.registry.get_or_connect(name, config).await
    }

    fn registered(
        &self,
        name: &str,
        config: &McpServerConfig,
        outcome: Result<&[String], &anyhow::Error>,
    ) {
        self.registry.servers.registered(
            &ServerKey::new(name, config),
            config,
            outcome,
            self.generation,
        );
    }
}

/// Tells a server's state how renewing its login during a call went, so its
/// health shows what the next call will do: needing a login after a renewal
/// failed or was postponed, connected after one succeeded.
struct ReportingReauthorizer {
    inner: Arc<dyn Reauthorizer>,
    servers: Arc<ServerStates>,
    key: ServerKey,
}

#[async_trait]
impl Reauthorizer for ReportingReauthorizer {
    async fn reauthorize(&self, server: &str) -> Result<()> {
        let result = self.inner.reauthorize(server).await;
        match &result {
            Ok(()) => self.servers.login_completed(&self.key),
            Err(_) => self.servers.login_failed(&self.key),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::ui_events::UiEvent;

    /// Renewals that only call `record`, renewing nothing.
    fn recording_renewal(
        record: impl Fn(&str, &McpServerConfig) + Send + Sync + 'static,
    ) -> LoginRenewal {
        LoginRenewal {
            after_connect: Box::new(move |name, config| {
                record(name, config);
                None
            }),
            during_calls: Box::new(|_| Arc::new(NoRenewal)),
        }
    }

    struct NoRenewal;

    #[async_trait]
    impl Reauthorizer for NoRenewal {
        async fn reauthorize(&self, server: &str) -> Result<()> {
            anyhow::bail!("MCP server '{server}' requires authorization")
        }
    }

    fn project_request(dir: &Path) -> RegistryRequest {
        RegistryRequest {
            project_dir: Some(dir.to_path_buf()),
            include_local_mcp: true,
            ..RegistryRequest::default()
        }
    }

    /// Two projects' registries are cached independently and stay valid at
    /// the same time — a run in one project must not invalidate the other's
    /// registry (the single-slot regression this module used to have).
    #[tokio::test]
    async fn distinct_projects_cache_independently() {
        let config = tempfile::tempdir().unwrap();
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        std::fs::write(project_a.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        std::fs::write(project_b.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let a = provider
                    .current_for(project_request(project_a.path()))
                    .await;
                let b = provider
                    .current_for(project_request(project_b.path()))
                    .await;
                assert!(
                    !Arc::ptr_eq(&a, &b),
                    "distinct projects, distinct registries"
                );

                // Alternating requests hit both caches — no thrash.
                let a2 = provider
                    .current_for(project_request(project_a.path()))
                    .await;
                let b2 = provider
                    .current_for(project_request(project_b.path()))
                    .await;
                assert!(
                    Arc::ptr_eq(&a, &a2),
                    "project A stays cached across B's build"
                );
                assert!(
                    Arc::ptr_eq(&b, &b2),
                    "project B stays cached across A's build"
                );
            },
        )
        .await;
    }

    /// A request without (trusted) local MCP shares the global-only registry,
    /// whatever its project directory is.
    #[tokio::test]
    async fn without_local_mcp_all_projects_share_the_global_registry() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let global = provider.current().await;
                let projected = provider
                    .current_for(RegistryRequest {
                        project_dir: Some(project.path().to_path_buf()),
                        include_local_mcp: false,
                        ..RegistryRequest::default()
                    })
                    .await;
                assert!(Arc::ptr_eq(&global, &projected));
            },
        )
        .await;
    }

    /// Editing a project's `.mcp.json` rebuilds that project's registry.
    #[tokio::test]
    async fn local_mcp_json_edit_rebuilds() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let before = provider.current_for(project_request(project.path())).await;
                std::fs::write(project.path().join(".mcp.json"), r#"{ "mcpServers": {} }"#)
                    .unwrap();
                let after = provider.current_for(project_request(project.path())).await;
                assert!(!Arc::ptr_eq(&before, &after), "changed .mcp.json rebuilds");
            },
        )
        .await;
    }

    /// A new OAuth token file under the config dir's `mcp-oauth/` (a login
    /// stored by the CLI, `mcp-login`) rebuilds the registry, so the
    /// authorized server's tools appear on the next run without restarting
    /// the app.
    #[tokio::test]
    async fn a_new_token_file_rebuilds() {
        let config = tempfile::tempdir().unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let before = provider.current().await;
                // Simulate the interactive login writing a token file.
                let oauth_dir = config.path().join("mcp-oauth");
                std::fs::create_dir_all(&oauth_dir).unwrap();
                std::fs::write(oauth_dir.join("sap_knowledge.json"), r#"{"client_id":"x"}"#)
                    .unwrap();
                let after = provider.current().await;
                assert!(
                    !Arc::ptr_eq(&before, &after),
                    "a new OAuth token must invalidate the cached registry"
                );
            },
        )
        .await;
    }

    fn health_events(
        subscription: &mut crate::session::event_stream::Subscription,
    ) -> Vec<BTreeMap<String, McpServerHealth>> {
        use futures::FutureExt;
        let mut seen = Vec::new();
        while let Some(Ok(event)) = subscription.recv().now_or_never() {
            if let crate::session::event_stream::EventPayload::Ui(
                UiEvent::McpServerStatusChanged { statuses },
            ) = event.payload
            {
                assert!(event.session_id.is_none(), "statuses are app-scoped");
                seen.push(statuses);
            }
        }
        seen
    }

    /// A server that cannot start reports its error, and a restart tries
    /// again: `Connecting` first, then the outcome.
    #[tokio::test]
    async fn failing_server_reports_its_error_and_restart_retries() {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            r#"{ "servers": { "broken": { "command": "/surely/not/an/mcp-server" } } }"#,
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let events = EventStream::new();
                let mut subscription = events.subscribe();
                provider.set_event_stream(events);

                let _registry = provider.current().await;
                let Some(McpServerHealth::Failed { error }) = provider.statuses().remove("broken")
                else {
                    panic!("expected a failure, got {:?}", provider.statuses());
                };
                assert!(error.contains("failed to launch"), "{error}");
                health_events(&mut subscription);

                let before = provider.current().await;
                let after = provider.restart("broken", RegistryRequest::default()).await;
                assert!(
                    !Arc::ptr_eq(&before, &after),
                    "a restart rebuilds the registry"
                );
                let states: Vec<_> = health_events(&mut subscription)
                    .into_iter()
                    .map(|statuses| statuses["broken"].clone())
                    .collect();
                assert_eq!(states.first(), Some(&McpServerHealth::Connecting));
                assert!(matches!(
                    states.last(),
                    Some(McpServerHealth::Failed { .. })
                ));
            },
        )
        .await;
    }

    /// An HTTP server from a project's `.mcp.json` that demands OAuth, with
    /// no login yet, waits for one (rather than reading as a plain failure),
    /// and no browser opens on its own.
    #[tokio::test]
    async fn server_without_login_needs_one() {
        use axum::http::StatusCode;

        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [(
                        "WWW-Authenticate",
                        "Bearer resource_metadata=\"https://auth.example.com/.well-known/oauth-protected-resource\"",
                    )],
                    "authorization required",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".mcp.json"),
            format!(r#"{{ "mcpServers": {{ "remote": {{ "type": "http", "url": "http://{addr}/mcp" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let _registry = provider
                    .current_for(RegistryRequest {
                        project_dir: Some(project.path().to_path_buf()),
                        include_local_mcp: true,
                        ..RegistryRequest::default()
                    })
                    .await;
                assert_eq!(
                    provider.statuses().remove("remote"),
                    Some(McpServerHealth::NeedsLogin)
                );
                assert!(
                    std::fs::read_dir(crate::tools::mcp::mcp_oauth_dir())
                        .map_or(true, |mut entries| entries.next().is_none())
                );
            },
        )
        .await;
        server.abort();
    }

    /// An HTTP endpoint that answers everything with `401` and an OAuth
    /// challenge; returns its URL and the server task.
    async fn spawn_auth_required_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::http::StatusCode;
        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [(
                        "WWW-Authenticate",
                        "Bearer resource_metadata=\"https://auth.example.com/.well-known/oauth-protected-resource\"",
                    )],
                    "authorization required",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}/mcp"), server)
    }

    /// An MCP server offering one tool, `echo`.
    struct Echo;

    impl rmcp::ServerHandler for Echo {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            rmcp::model::ServerConfig::new(
                rmcp::model::ServerCapabilities::builder()
                    .enable_tools()
                    .build(),
            )
        }

        async fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
        ) -> Result<rmcp::model::ListToolsResult, rmcp::model::ErrorData> {
            let schema = serde_json::json!({ "type": "object" });
            let serde_json::Value::Object(schema) = schema else {
                unreachable!()
            };
            Ok(rmcp::model::ListToolsResult::with_all_items(vec![
                rmcp::model::Tool::new("echo", "Echo", Arc::new(schema)),
            ]))
        }
    }

    /// [`Echo`] over HTTP. While the returned flag is set, every request gets
    /// a `401` OAuth challenge, as when the login expired. Returns the URL,
    /// the flag and the server task.
    async fn spawn_echo_server() -> (
        String,
        Arc<std::sync::atomic::AtomicBool>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::response::IntoResponse;
        use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
        use rmcp::transport::streamable_http_server::tower::{
            StreamableHttpServerConfig, StreamableHttpService,
        };
        use std::sync::atomic::Ordering;

        let expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let service = StreamableHttpService::new(
            || Ok(Echo),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let flag = expired.clone();
        let router =
            axum::Router::new()
                .nest_service("/mcp", service)
                .layer(axum::middleware::from_fn(
                    move |request: axum::extract::Request, next: axum::middleware::Next| {
                        let flag = flag.clone();
                        async move {
                            if flag.load(Ordering::SeqCst) {
                                return (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    [("WWW-Authenticate", "Bearer error=\"invalid_token\"")],
                                    "token expired",
                                )
                                    .into_response();
                            }
                            next.run(request).await
                        }
                    },
                ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}/mcp"), expired, server)
    }

    /// The pooled connection of the global server `name`.
    fn pooled(provider: &ConfigToolRegistry, name: &str) -> Arc<McpServerConnection> {
        let config = crate::tools::mcp::resolve_mcp_server(name, None).unwrap();
        provider
            .servers
            .pooled_connection(&ServerKey::new(name, &config))
            .expect("a pooled connection")
    }

    /// An HTTP server whose session ended still reads as connected — its
    /// next request reopens it — and a rebuilt registry lists its tools
    /// again.
    #[tokio::test]
    async fn a_rebuild_reopens_an_ended_http_session() {
        let (url, _expired, server) = spawn_echo_server().await;
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "echo": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let global = provider.current().await;
                assert!(global.get("mcp__echo__echo").is_some());
                pooled(&provider, "echo").close();
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::Connected { tools: 1 })
                );

                let rebuilt = provider.current_for(project_request(project.path())).await;
                assert!(rebuilt.get("mcp__echo__echo").is_some());
                assert!(!pooled(&provider, "echo").is_closed());
            },
        )
        .await;
        server.abort();
    }

    /// A stdio server whose process exited reads as failed, and a rebuilt
    /// registry launches it again instead of keeping the dead connection.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_rebuild_relaunches_an_exited_stdio_server() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        // Configured as stdio; the first connection is an in-process server
        // over a pipe, pooled by hand, whose end stands for the process
        // exiting. Launching the command fails.
        std::fs::write(
            config.path().join("mcp-servers.json"),
            r#"{ "servers": { "pipe": { "command": "unused" } } }"#,
        )
        .unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                use rmcp::ServiceExt;
                let provider = ConfigToolRegistry::new();
                let server_config = crate::tools::mcp::resolve_mcp_server("pipe", None).unwrap();
                let key = ServerKey::new("pipe", &server_config);
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let server = tokio::spawn(async move {
                    let service = Echo.serve(server_io).await.unwrap();
                    let _ = service.waiting().await;
                });
                let connection = Arc::new(
                    McpServerConnection::connect_transport("pipe", client_io)
                        .await
                        .unwrap(),
                );
                provider.servers.connect_lock(&key, &server_config);
                provider.servers.pool(&key, &connection);
                provider.servers.registered(
                    &key,
                    &server_config,
                    Ok(&["mcp__pipe__echo".to_string()]),
                    0,
                );

                server.abort();
                let _ = server.await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert!(connection.is_closed());
                assert!(matches!(
                    provider.statuses().remove("pipe"),
                    Some(McpServerHealth::Failed { .. })
                ));
                assert!(provider.servers.pooled_connection(&key).is_none());

                // The rebuild launches the (here: missing) command again.
                let _rebuilt = provider.current_for(project_request(project.path())).await;
                let Some(McpServerHealth::Failed { error }) = provider.statuses().remove("pipe")
                else {
                    panic!("expected a failure, got {:?}", provider.statuses());
                };
                assert!(error.contains("failed to launch"), "{error}");
            },
        )
        .await;
    }

    /// A rebuild that finds a pooled server's login expired renews nothing
    /// for a session that has the server switched off; the login is renewed
    /// once a session that has it on asks.
    #[tokio::test]
    async fn a_rebuild_never_renews_a_login_for_a_session_with_the_server_off() {
        use std::sync::Mutex as StdMutex;
        use std::sync::atomic::Ordering;

        let (url, expired, server) = spawn_echo_server().await;
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "echo": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let renewed = Arc::new(StdMutex::new(Vec::<String>::new()));
                let provider = ConfigToolRegistry::with_login_renewal(false, {
                    let renewed = renewed.clone();
                    recording_renewal(move |name, _| renewed.lock().unwrap().push(name.to_string()))
                });
                let _global = provider.current().await;
                expired.store(true, Ordering::SeqCst);

                let off = RegistryRequest {
                    session_disabled_mcp_servers: Some(vec!["echo".to_string()]),
                    ..project_request(project.path())
                };
                let registry = provider.current_for(off.clone()).await;
                assert!(registry.get("mcp__echo__echo").is_none());
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::NeedsLogin)
                );
                assert!(renewed.lock().unwrap().is_empty());

                let on = RegistryRequest {
                    session_disabled_mcp_servers: Some(Vec::new()),
                    ..off
                };
                let _registry = provider.current_for(on).await;
                assert_eq!(*renewed.lock().unwrap(), vec!["echo".to_string()]);
            },
        )
        .await;
        server.abort();
    }

    /// "Logs in" by lifting the server's expiry, unless told to postpone.
    struct FakeLogin {
        expired: Arc<std::sync::atomic::AtomicBool>,
        postpone: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Reauthorizer for FakeLogin {
        async fn reauthorize(&self, _server: &str) -> Result<()> {
            use std::sync::atomic::Ordering;
            if self.postpone.load(Ordering::SeqCst) {
                anyhow::bail!("logging in again was postponed");
            }
            self.expired.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A renewal during a call that fails or is postponed shows the server
    /// as needing a login (its row offers *Log in*); a successful one shows
    /// it connected again.
    #[tokio::test]
    async fn renewals_during_calls_show_in_the_servers_state() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (url, expired, server) = spawn_echo_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "echo": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let postpone = Arc::new(AtomicBool::new(true));
                let provider = ConfigToolRegistry::with_login_renewal(
                    false,
                    LoginRenewal {
                        after_connect: Box::new(|_, _| None),
                        during_calls: Box::new({
                            let expired = expired.clone();
                            let postpone = postpone.clone();
                            move |_| {
                                Arc::new(FakeLogin {
                                    expired: expired.clone(),
                                    postpone: postpone.clone(),
                                })
                            }
                        }),
                    },
                );
                let _registry = provider.current().await;
                let connection = pooled(&provider, "echo");
                expired.store(true, Ordering::SeqCst);

                let error = connection.call_tool("echo", None).await.unwrap_err();
                assert!(format!("{error:#}").contains("postponed"), "{error:#}");
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::NeedsLogin)
                );

                postpone.store(false, Ordering::SeqCst);
                // `Echo` answers no calls; the login is what counts here.
                let _ = connection.call_tool("echo", None).await;
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::Connected { tools: 1 })
                );
            },
        )
        .await;
        server.abort();
    }

    /// A renewal started after a connect found the login expired shows how
    /// it ended: a failed one keeps the server needing a login, a completed
    /// one leaves it not connected until the next build connects it.
    #[tokio::test]
    async fn renewals_after_a_connect_show_in_the_servers_state() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (url, server) = spawn_auth_required_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "remote": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let succeed = Arc::new(AtomicBool::new(false));
                let provider = ConfigToolRegistry::with_login_renewal(
                    false,
                    LoginRenewal {
                        after_connect: Box::new({
                            let succeed = succeed.clone();
                            move |_, _| {
                                let ok = succeed.load(Ordering::SeqCst);
                                Some(Box::pin(async move {
                                    if ok {
                                        Ok(())
                                    } else {
                                        Err(anyhow::anyhow!("the browser login failed"))
                                    }
                                }))
                            }
                        }),
                        during_calls: Box::new(|_| Arc::new(NoRenewal)),
                    },
                );
                let session = RegistryRequest {
                    session_disabled_mcp_servers: Some(Vec::new()),
                    ..RegistryRequest::default()
                };
                let settled = || async {
                    for _ in 0..100 {
                        tokio::task::yield_now().await;
                    }
                };

                let _registry = provider.current_for(session.clone()).await;
                settled().await;
                assert_eq!(
                    provider.statuses().remove("remote"),
                    Some(McpServerHealth::NeedsLogin)
                );

                // The next connect finds the login expired again.
                succeed.store(true, Ordering::SeqCst);
                let _restarted = provider.restart("remote", session).await;
                settled().await;
                assert_eq!(provider.statuses().remove("remote"), None);
            },
        )
        .await;
        server.abort();
    }

    /// A login asked for by the user (the settings' *Authenticate*, the
    /// *Tools* menu's *Log in*) answers a question waiting for the server and
    /// joins the login already running for it, then shows the server as no
    /// longer needing one.
    #[tokio::test]
    async fn a_login_joins_the_running_one_and_answers_the_question() {
        let (url, server) = spawn_auth_required_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "remote": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new_interactive();
                let _registry = provider.current().await;
                assert_eq!(
                    provider.statuses().remove("remote"),
                    Some(McpServerHealth::NeedsLogin)
                );
                let remote = crate::tools::mcp::resolve_mcp_server("remote", None).unwrap();

                let requests = provider.login_requests.clone().unwrap();
                let question = tokio::spawn(async move { requests.confirm("remote").await });
                while provider.login_requests().is_empty() {
                    tokio::task::yield_now().await;
                }
                let running = crate::tools::mcp_auth::pretend_login_running("remote", &remote);

                let login = tokio::spawn({
                    let provider = provider.clone();
                    let remote = remote.clone();
                    async move { provider.login("remote", &remote).await }
                });
                assert!(question.await.unwrap(), "the question was answered");
                running.send(Ok(())).unwrap();
                login.await.unwrap().expect("the joined login succeeded");
                assert_eq!(provider.statuses().remove("remote"), None);
            },
        )
        .await;
        server.abort();
    }

    /// Stored OAuth credentials for `name`, configured as `server`, as a login
    /// or a refresh writes them; `stamp` sets the file's modification time.
    fn store_token(name: &str, server: &McpServerConfig, stamp: u64) {
        let path = crate::tools::mcp::mcp_oauth_token_path(name, server);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{ "client_id": "client-123", "token_response": {{
                    "access_token": "token-{stamp}", "token_type": "bearer",
                    "expires_in": 3600, "refresh_token": "refresh" }},
                    "token_received_at": {stamp} }}"#
            ),
        )
        .unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(stamp);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// rmcp saves the credentials on every silent token refresh: that must
    /// not rebuild the registries (listing everything again, and changing
    /// the system prompt when a catalog changed).
    #[tokio::test]
    async fn a_token_refresh_does_not_rebuild_registries() {
        let (url, _expired, server) = spawn_echo_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "echo": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let echo = crate::tools::mcp::resolve_mcp_server("echo", None).unwrap();
                store_token("echo", &echo, 1_000);
                let provider = ConfigToolRegistry::new();
                let before = provider.current().await;
                store_token("echo", &echo, 2_000);
                let after = provider.current().await;
                assert!(Arc::ptr_eq(&before, &after), "a refresh keeps the registry");
            },
        )
        .await;
        server.abort();
    }

    /// A login completed in the app rebuilds the registries on their next
    /// run, so the server's tools join them.
    #[tokio::test]
    async fn a_login_in_the_app_rebuilds_registries() {
        let (url, server) = spawn_auth_required_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "remote": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let before = provider.current().await;
                assert!(Arc::ptr_eq(&before, &provider.current().await));

                let remote = crate::tools::mcp::resolve_mcp_server("remote", None).unwrap();
                let running = crate::tools::mcp_auth::pretend_login_running("remote", &remote);
                running.send(Ok(())).unwrap();
                provider.login("remote", &remote).await.unwrap();
                let after = provider.current().await;
                assert!(!Arc::ptr_eq(&before, &after), "a login rebuilds");
            },
        )
        .await;
        server.abort();
    }

    /// A login the CLI (`mcp-login`, another process) stores in place of one
    /// the server rejected rebuilds the registries, though the token file
    /// existed before.
    #[tokio::test]
    async fn a_rejected_login_replaced_by_the_cli_rebuilds_registries() {
        let (url, server) = spawn_auth_required_server().await;
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "remote": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let remote = crate::tools::mcp::resolve_mcp_server("remote", None).unwrap();
                store_token("remote", &remote, 1_000);
                let provider = ConfigToolRegistry::new();
                let before = provider.current().await;
                assert_eq!(
                    provider.statuses().remove("remote"),
                    Some(McpServerHealth::NeedsLogin)
                );
                assert!(Arc::ptr_eq(&before, &provider.current().await));

                store_token("remote", &remote, 2_000);
                let after = provider.current().await;
                assert!(!Arc::ptr_eq(&before, &after), "the new login rebuilds");
            },
        )
        .await;
        server.abort();
    }

    /// A project whose server is slow to connect does not hold up building
    /// another project's registry.
    #[tokio::test]
    async fn a_slow_server_does_not_hold_up_another_project() {
        // Accepts connections and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hanging = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let config = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(
            slow.path().join(".mcp.json"),
            format!(r#"{{ "mcpServers": {{ "slow": {{ "type": "http", "url": "http://{addr}/mcp" }} }} }}"#),
        )
        .unwrap();
        std::fs::write(other.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let slow_build = tokio::spawn({
                    let provider = provider.clone();
                    let req = project_request(slow.path());
                    async move { provider.current_for(req).await }
                });
                while provider.statuses().get("slow") != Some(&McpServerHealth::Connecting) {
                    tokio::task::yield_now().await;
                }
                let other_build = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    provider.current_for(project_request(other.path())),
                )
                .await;
                assert!(
                    other_build.is_ok(),
                    "the other project waited for the slow one"
                );
                slow_build.abort();
            },
        )
        .await;
        hanging.abort();
    }

    /// A registry built while a tool call waits in a login does not wait for
    /// it: the server needs a login there. The session's renewal joins the
    /// running login instead of starting another, and once the login is done
    /// the server is connected and the registries are stale.
    #[tokio::test]
    async fn a_build_during_a_login_joins_it() {
        use std::sync::atomic::Ordering;

        let (url, expired, server) = spawn_echo_server().await;
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "echo": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let echo = crate::tools::mcp::resolve_mcp_server("echo", None).unwrap();
                // A previous login, so its expiry is renewed.
                store_token("echo", &echo, 1_000);
                let provider = ConfigToolRegistry::new();
                let global = provider.current().await;
                let finish = crate::tools::mcp_auth::pretend_login_running("echo", &echo);
                assert!(crate::tools::mcp_auth::login_running("echo", &echo));

                expired.store(true, Ordering::SeqCst);
                let connection = pooled(&provider, "echo");
                let call = tokio::spawn({
                    let connection = connection.clone();
                    async move { connection.call_tool("echo", None).await }
                });
                // Wait until the call waits in the login.
                for _ in 0..200 {
                    let error = connection.list_tools().await.unwrap_err();
                    if format!("{error:#}").contains("in progress") {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }

                let session = RegistryRequest {
                    session_disabled_mcp_servers: Some(Vec::new()),
                    ..project_request(project.path())
                };
                let registry = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    provider.current_for(session),
                )
                .await
                .expect("the build waited for the login");
                assert!(registry.get("mcp__echo__echo").is_none());
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::NeedsLogin)
                );
                // The renewal joined it: still the one login, not ended.
                assert!(crate::tools::mcp_auth::login_running("echo", &echo));

                expired.store(false, Ordering::SeqCst);
                finish.send(Ok(())).unwrap();
                // `Echo` answers no calls; that the call ends is what counts.
                let _ = call.await.unwrap();
                for _ in 0..100 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    provider.statuses().remove("echo"),
                    Some(McpServerHealth::Connected { tools: 1 })
                );
                assert!(!Arc::ptr_eq(&global, &provider.current().await));
            },
        )
        .await;
        server.abort();
    }

    /// A project server that shares a global server's name is another
    /// server: its failure neither replaces the global server's need for a
    /// login nor gets that login renewed, and restarting it in the project
    /// leaves the global server alone.
    #[tokio::test]
    async fn servers_sharing_a_name_keep_their_own_state() {
        use std::sync::Mutex as StdMutex;

        let (url, server) = spawn_auth_required_server().await;
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "x": {{ "url": "{url}" }} }} }}"#),
        )
        .unwrap();
        let local = r#"{ "mcpServers": { "x": { "command": "/surely/not/an/mcp-server" } } }"#;
        std::fs::write(project.path().join(".mcp.json"), local).unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let renewed = Arc::new(StdMutex::new(Vec::<McpServerConfig>::new()));
                let provider = ConfigToolRegistry::with_login_renewal(false, {
                    let renewed = renewed.clone();
                    recording_renewal(move |_, config| renewed.lock().unwrap().push(config.clone()))
                });
                let _global = provider.current().await;
                assert_eq!(
                    provider.statuses().remove("x"),
                    Some(McpServerHealth::NeedsLogin)
                );
                let in_project = RegistryRequest {
                    session_disabled_mcp_servers: Some(Vec::new()),
                    ..project_request(project.path())
                };
                let _local = provider.current_for(in_project.clone()).await;
                assert!(matches!(
                    provider.statuses().remove("x"),
                    Some(McpServerHealth::Failed { .. })
                ));
                // The global server still needs its login renewed.
                let renewed_urls = |renewed: &[McpServerConfig]| {
                    renewed
                        .iter()
                        .map(|config| serde_json::to_string(&config.transport).unwrap())
                        .collect::<Vec<_>>()
                };
                assert_eq!(renewed.lock().unwrap().len(), 1);
                assert!(renewed_urls(&renewed.lock().unwrap())[0].contains(&url));

                // Restarting the project's server leaves the global one's
                // state as it was: its login is not renewed again, and it is
                // not reported as connecting.
                let _restarted = provider.restart("x", in_project).await;
                assert_eq!(renewed.lock().unwrap().len(), 1);
                let global_key = ServerKey::new(
                    "x",
                    &crate::tools::mcp::resolve_mcp_server("x", None).unwrap(),
                );
                assert_eq!(
                    provider.servers.health(&global_key),
                    Some(McpServerHealth::NeedsLogin)
                );
            },
        )
        .await;
        server.abort();
    }

    /// An expired login is renewed only for a session that has the server
    /// switched on — not for the pre-warm, not for a session that switched
    /// it off — and only once per failed connect.
    #[tokio::test]
    async fn expired_login_is_renewed_only_for_a_session_that_wants_the_server() {
        use axum::http::StatusCode;
        use std::sync::Mutex as StdMutex;

        let router = axum::Router::new().route(
            "/mcp",
            axum::routing::any(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [(
                        "WWW-Authenticate",
                        "Bearer resource_metadata=\"https://auth.example.com/.well-known/oauth-protected-resource\"",
                    )],
                    "authorization required",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            format!(r#"{{ "servers": {{ "remote": {{ "url": "http://{addr}/mcp" }} }} }}"#),
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let renewed = Arc::new(StdMutex::new(Vec::<String>::new()));
                let provider = ConfigToolRegistry::with_login_renewal(false, {
                    let renewed = renewed.clone();
                    recording_renewal(move |name, _| renewed.lock().unwrap().push(name.to_string()))
                });
                let session = |disabled: &[&str]| RegistryRequest {
                    session_disabled_mcp_servers: Some(
                        disabled.iter().map(|name| name.to_string()).collect(),
                    ),
                    ..RegistryRequest::default()
                };

                let _warm = provider.current().await;
                assert_eq!(
                    provider.statuses().remove("remote"),
                    Some(McpServerHealth::NeedsLogin)
                );
                assert!(
                    renewed.lock().unwrap().is_empty(),
                    "the pre-warm renews nothing"
                );

                let _off = provider.current_for(session(&["remote"])).await;
                assert!(
                    renewed.lock().unwrap().is_empty(),
                    "a session with the server off renews nothing"
                );

                let _on = provider.current_for(session(&[])).await;
                assert_eq!(*renewed.lock().unwrap(), vec!["remote".to_string()]);

                let _again = provider.current_for(session(&[])).await;
                assert_eq!(renewed.lock().unwrap().len(), 1, "renewed once per connect");
            },
        )
        .await;
        server.abort();
    }

    /// A server skipped while loading the configuration (an unresolvable
    /// `${VAR}`) reads as failed with the reason, not as not connected.
    #[tokio::test]
    async fn skipped_server_reports_why() {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("mcp-servers.json"),
            r#"{ "servers": { "needs-secret": {
                "command": "/surely/not/an/mcp-server",
                "env": { "TOKEN": "${MCP_TEST_SURELY_UNSET}" }
            } } }"#,
        )
        .unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let _registry = provider.current().await;
                let Some(McpServerHealth::Failed { error }) =
                    provider.statuses().remove("needs-secret")
                else {
                    panic!("expected a failure, got {:?}", provider.statuses());
                };
                assert!(error.contains("MCP_TEST_SURELY_UNSET"), "{error}");
            },
        )
        .await;
    }

    /// Restarting a server the registry does not include (e.g. switched off
    /// in the configuration) does not leave it "connecting".
    #[tokio::test]
    async fn restarting_an_unknown_server_settles() {
        let config = tempfile::tempdir().unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let _registry = provider.restart("gone", RegistryRequest::default()).await;
                assert!(provider.statuses().is_empty());
            },
        )
        .await;
    }

    /// The cache holds only weak references: once nothing uses a registry any
    /// more, it is gone (with its MCP connections) and a later request builds
    /// afresh instead of resurrecting stale state.
    #[tokio::test]
    async fn cache_does_not_keep_registries_alive() {
        let config = tempfile::tempdir().unwrap();
        temp_env::async_with_vars(
            [("CODE_ASSISTANT_CONFIG_DIR", Some(config.path()))],
            async {
                let provider = ConfigToolRegistry::new();
                let registry = provider.current().await;
                let weak = Arc::downgrade(&registry);
                drop(registry);
                assert!(
                    weak.upgrade().is_none(),
                    "the cache must not hold a strong reference"
                );
                // A later request simply rebuilds.
                let _rebuilt = provider.current().await;
            },
        )
        .await;
    }
}
