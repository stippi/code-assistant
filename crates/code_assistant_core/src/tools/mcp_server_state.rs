//! What [`ConfigToolRegistry`](super::ConfigToolRegistry) knows about each
//! MCP server: its pooled connection, how it fared, and whether it waits for
//! a login.
//!
//! A server is identified by its name plus its transport configuration
//! ([`ServerKey`]), like the connection pool: a project's server that shares
//! a global server's name is a different server with its own state. The
//! frontends see the servers by name ([`ServerStates::statuses`]); when two
//! servers share a name, the one whose state changed last speaks for it.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::SystemTime;

use mcp_client::{McpServerConfig, McpServerConnection};

use crate::session::event_stream::EventStream;
use crate::ui::ui_events::{McpServerHealth, UiEvent};

/// Identity of an MCP server: its name plus its transport configuration. A
/// changed transport (command, url, headers, …) is another server, so a
/// stale connection is not reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ServerKey {
    name: String,
    transport: String,
}

impl ServerKey {
    pub fn new(name: &str, config: &McpServerConfig) -> Self {
        Self {
            name: name.to_string(),
            transport: serde_json::to_string(&config.transport).unwrap_or_default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Whether a server waits for a login.
#[derive(Debug, Clone, PartialEq)]
enum Login {
    /// It has one, or needs none.
    Fine,
    /// The server demands a login the app does not hold, or the last attempt
    /// to renew one failed or was postponed.
    Needed {
        /// Whether a session that has the server switched on should renew the
        /// login: set when a connect or listing found it expired, cleared
        /// once a renewal started.
        renew: bool,
        /// When its token file was last modified as the login was found
        /// missing: a change means a login was stored outside the app (the
        /// CLI's `mcp-login`). A refresh cannot change it, since a login
        /// that is needed does not work.
        token_modified: Option<SystemTime>,
    },
}

impl Login {
    fn needed(renew: bool, config: &McpServerConfig, key: &ServerKey) -> Self {
        Self::Needed {
            renew,
            token_modified: token_modified(key, config),
        }
    }
}

/// When the token file of server `key` was last modified, if it has one.
fn token_modified(key: &ServerKey, config: &McpServerConfig) -> Option<SystemTime> {
    if !config.transport.is_http() {
        return None;
    }
    std::fs::metadata(crate::tools::mcp::mcp_oauth_token_path(key.name(), config))
        .and_then(|meta| meta.modified())
        .ok()
}

/// The state of one server.
struct ServerState {
    config: McpServerConfig,
    /// The pooled connection; weak, registries own it.
    connection: Weak<McpServerConnection>,
    /// Held while connecting, so concurrent builds connect a server once.
    connecting: Arc<tokio::sync::Mutex<()>>,
    /// `None` until a build tried the server.
    health: Option<McpServerHealth>,
    /// How many tools it contributed when it was last listed.
    tools: usize,
    login: Login,
    /// The [`ServerStates::generation`] its last login completed in.
    logged_in: u64,
    /// When the state last changed, for choosing between servers sharing a
    /// name.
    changed: u64,
}

impl ServerState {
    fn new(config: &McpServerConfig) -> Self {
        Self {
            config: config.clone(),
            connection: Weak::new(),
            connecting: Arc::default(),
            health: None,
            tools: 0,
            login: Login::Fine,
            logged_in: 0,
            changed: 0,
        }
    }

    /// The live connection, unless it ended for good: a stdio server whose
    /// process exited stays dead, an HTTP session reopens on its next
    /// request.
    fn usable_connection(&self) -> Option<Arc<McpServerConnection>> {
        let connection = self.connection.upgrade()?;
        (!connection.is_closed() || self.config.transport.is_http()).then_some(connection)
    }

    /// What the frontends see: `None` while not connected.
    fn visible_health(&self) -> Option<McpServerHealth> {
        let health = self.health.clone()?;
        if !matches!(health, McpServerHealth::Connected { .. }) {
            return Some(health);
        }
        // Dropped with the last registry that used it.
        self.connection.upgrade()?;
        if self.usable_connection().is_none() {
            return Some(McpServerHealth::Failed {
                error: "The connection to the server closed".to_string(),
            });
        }
        Some(health)
    }
}

/// The states of all servers that were connected or tried.
#[derive(Default)]
pub(crate) struct ServerStates {
    servers: Mutex<HashMap<ServerKey, ServerState>>,
    /// Counts state changes, see [`ServerState::changed`].
    clock: AtomicU64,
    /// Counts the events after which a cached registry may lack a server's
    /// tools or hold a closed connection: completed logins and restarts.
    generation: AtomicU64,
    /// Where state changes are published, once wired.
    events: OnceLock<EventStream>,
}

impl ServerStates {
    pub fn set_event_stream(&self, events: EventStream) {
        let _ = self.events.set(events);
    }

    /// Registries built in an older generation are stale.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Make every registry built so far stale.
    pub fn invalidate_registries(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Make every registry built so far stale if a server that needs a login
    /// got one stored outside the app since (its token file changed).
    pub fn notice_logins_stored_elsewhere(&self) {
        let mut stored = false;
        for (key, state) in self.locked().iter_mut() {
            if let Login::Needed {
                token_modified: seen,
                ..
            } = &mut state.login
            {
                let now = token_modified(key, &state.config);
                if now != *seen {
                    *seen = now;
                    stored = true;
                }
            }
        }
        if stored {
            self.invalidate_registries();
        }
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<ServerKey, ServerState>> {
        self.servers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the state of server `key`, configured as `config`, and publish
    /// what the frontends see when that changed.
    fn update(
        &self,
        key: &ServerKey,
        config: &McpServerConfig,
        change: impl FnOnce(&mut ServerState),
    ) {
        let before = self.statuses();
        {
            let mut servers = self.locked();
            let state = servers
                .entry(key.clone())
                .or_insert_with(|| ServerState::new(config));
            change(state);
            state.changed = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
        }
        if self.statuses() != before {
            self.publish();
        }
    }

    /// Change the state of a server only if it is known.
    fn update_known(&self, key: &ServerKey, change: impl FnOnce(&mut ServerState)) {
        let config = match self.locked().get(key) {
            Some(state) => state.config.clone(),
            None => return,
        };
        self.update(key, &config, change);
    }

    fn publish(&self) {
        if let Some(events) = self.events.get() {
            events.publish_app(UiEvent::McpServerStatusChanged {
                statuses: self.statuses(),
            });
        }
    }

    /// What the frontends see of every server, by name: a server whose
    /// connections were all dropped reads as not connected (no entry), a
    /// stdio server whose process exited as failed.
    pub fn statuses(&self) -> BTreeMap<String, McpServerHealth> {
        let servers = self.locked();
        let mut latest: BTreeMap<String, (u64, McpServerHealth)> = BTreeMap::new();
        for (key, state) in servers.iter() {
            let Some(health) = state.visible_health() else {
                continue;
            };
            match latest.get(key.name()) {
                Some((changed, _)) if *changed > state.changed => {}
                _ => {
                    latest.insert(key.name().to_string(), (state.changed, health));
                }
            }
        }
        latest
            .into_iter()
            .map(|(name, (_, health))| (name, health))
            .collect()
    }

    /// The recorded health of `key`, whatever the frontends see.
    #[cfg(test)]
    pub fn health(&self, key: &ServerKey) -> Option<McpServerHealth> {
        self.locked().get(key)?.health.clone()
    }

    /// The lock to hold while connecting `key`.
    pub fn connect_lock(
        &self,
        key: &ServerKey,
        config: &McpServerConfig,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.locked()
            .entry(key.clone())
            .or_insert_with(|| ServerState::new(config))
            .connecting
            .clone()
    }

    /// The pooled connection of `key`, unless there is none or it ended for
    /// good (see [`ServerState::usable_connection`]). A build that finds a
    /// stdio server's process exited launches it again; that happens once
    /// per registry build, never per call.
    pub fn pooled_connection(&self, key: &ServerKey) -> Option<Arc<McpServerConnection>> {
        self.locked().get(key)?.usable_connection()
    }

    /// `key` is being connected.
    pub fn connecting(&self, key: &ServerKey, config: &McpServerConfig) {
        self.update(key, config, |state| {
            state.health = Some(McpServerHealth::Connecting)
        });
    }

    /// Pool `connection` as `key`'s.
    pub fn pool(&self, key: &ServerKey, connection: &Arc<McpServerConnection>) {
        if let Some(state) = self.locked().get_mut(key) {
            state.connection = Arc::downgrade(connection);
        }
    }

    /// Take over how `key` fared in a registry build that started in
    /// `generation`: the tools it contributed, or the error that prevented
    /// it. A login it found missing is not taken over when a login completed
    /// after the build started: the build's next run sees the fresh one.
    pub fn registered(
        &self,
        key: &ServerKey,
        config: &McpServerConfig,
        outcome: Result<&[String], &anyhow::Error>,
        generation: u64,
    ) {
        self.update(key, config, |state| match outcome {
            Ok(tools) => {
                state.tools = tools.len();
                state.health = Some(McpServerHealth::Connected { tools: tools.len() });
                state.login = Login::Fine;
            }
            Err(error)
                if error
                    .downcast_ref::<mcp_client::AuthorizationRequired>()
                    .is_some() =>
            {
                if state.logged_in > generation {
                    return;
                }
                state.health = Some(McpServerHealth::NeedsLogin);
                state.login = Login::needed(true, config, key);
            }
            Err(error) => {
                state.health = Some(McpServerHealth::Failed {
                    error: format!("{error:#}"),
                });
            }
        });
    }

    /// The servers whose expired login a session that does not switch off
    /// any of `disabled` should renew now; each is handed out once per
    /// failed connect or listing.
    pub fn take_logins_to_renew(&self, disabled: &[String]) -> Vec<(ServerKey, McpServerConfig)> {
        let mut servers = self.locked();
        servers
            .iter_mut()
            .filter(|(key, state)| {
                matches!(state.login, Login::Needed { renew: true, .. })
                    && !disabled.iter().any(|name| name == key.name())
            })
            .map(|(key, state)| {
                if let Login::Needed { renew, .. } = &mut state.login {
                    *renew = false;
                }
                (key.clone(), state.config.clone())
            })
            .collect()
    }

    /// A login of `key` completed: it needs none any more, and reads as
    /// connected while it has a connection (that renewed its login during a
    /// call), else as not connected until a build connects it. Registries
    /// built meanwhile lack its tools, so they are all stale.
    pub fn login_completed(&self, key: &ServerKey) {
        self.invalidate_registries();
        let generation = self.generation();
        self.update_known(key, |state| {
            state.login = Login::Fine;
            state.logged_in = generation;
            state.health = state
                .usable_connection()
                .map(|_| McpServerHealth::Connected { tools: state.tools });
        });
    }

    /// A login of `key` failed or was postponed: it needs one, which the
    /// user starts.
    pub fn login_failed(&self, key: &ServerKey) {
        self.update_known(key, |state| {
            state.health = Some(McpServerHealth::NeedsLogin);
            state.login = Login::needed(false, &state.config, key);
        });
    }

    /// The server's connection is being restarted: forget it, closing it if
    /// still open (calls in flight on it fail).
    pub fn close(&self, key: &ServerKey) {
        let connection = self
            .locked()
            .get_mut(key)
            .and_then(|state| std::mem::take(&mut state.connection).upgrade());
        if let Some(connection) = connection {
            connection.close();
        }
    }

    /// Forget the health of `key` if it still reads `Connecting`: the build
    /// that was to connect it did not include it.
    pub fn settle_connecting(&self, key: &ServerKey) {
        let connecting = self
            .locked()
            .get(key)
            .is_some_and(|state| state.health == Some(McpServerHealth::Connecting));
        if connecting {
            self.update_known(key, |state| state.health = None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_client::McpTransport;

    pub(crate) fn cfg(transport: McpTransport) -> McpServerConfig {
        McpServerConfig {
            transport,
            enabled: true,
            off_in_new_sessions: false,
            enabled_tools: None,
            disabled_tools: Vec::new(),
        }
    }

    #[test]
    fn server_keys_are_stable_and_transport_sensitive() {
        let stdio = cfg(McpTransport::stdio("uv"));
        assert_eq!(
            ServerKey::new("srv", &stdio),
            ServerKey::new("srv", &cfg(McpTransport::stdio("uv"))),
            "same name + transport is the same server"
        );
        let http = cfg(McpTransport::http("https://host/mcp"));
        assert_ne!(
            ServerKey::new("srv", &stdio),
            ServerKey::new("srv", &http),
            "a changed transport is another server"
        );
        assert_ne!(
            ServerKey::new("srv", &stdio),
            ServerKey::new("other", &stdio),
            "the server name distinguishes servers"
        );
    }

    /// A build that started before a login completed and then reports the
    /// login missing does not take the fresh login back: no renewal starts.
    #[test]
    fn an_older_build_does_not_undo_a_completed_login() {
        let states = ServerStates::default();
        let config = cfg(McpTransport::http("https://remote.example.com/mcp"));
        let key = ServerKey::new("remote", &config);
        let needs_login = anyhow::Error::new(mcp_client::AuthorizationRequired {
            server: "remote".into(),
            challenge: String::new(),
        });
        states.registered(&key, &config, Err(&needs_login), states.generation());
        assert_eq!(states.take_logins_to_renew(&[]).len(), 1);

        let build_started = states.generation();
        states.login_completed(&key);
        states.registered(&key, &config, Err(&needs_login), build_started);
        assert!(states.take_logins_to_renew(&[]).is_empty());
        assert_eq!(states.health(&key), None);

        // A build that started after the login does report a missing one.
        states.registered(&key, &config, Err(&needs_login), states.generation());
        assert_eq!(states.health(&key), Some(McpServerHealth::NeedsLogin));
    }

    /// Two servers sharing a name keep their own state; the frontends see
    /// the one that changed last.
    #[test]
    fn servers_sharing_a_name_keep_their_own_state() {
        let states = ServerStates::default();
        let global = cfg(McpTransport::http("https://global.example.com/mcp"));
        let project = cfg(McpTransport::http("http://127.0.0.1:9/mcp"));
        let global_key = ServerKey::new("x", &global);
        let project_key = ServerKey::new("x", &project);

        let needs_login = anyhow::Error::new(mcp_client::AuthorizationRequired {
            server: "x".into(),
            challenge: String::new(),
        });
        states.registered(&global_key, &global, Err(&needs_login), 0);
        states.registered(&project_key, &project, Err(&anyhow::anyhow!("refused")), 0);
        assert!(matches!(
            states.statuses().get("x"),
            Some(McpServerHealth::Failed { .. })
        ));

        // The project server's failure did not touch the global server's
        // login: only that one is renewed.
        let renew = states.take_logins_to_renew(&[]);
        assert_eq!(renew.len(), 1);
        assert_eq!(renew[0].0, global_key);
        assert_eq!(
            states.locked()[&global_key].health,
            Some(McpServerHealth::NeedsLogin)
        );
    }
}
