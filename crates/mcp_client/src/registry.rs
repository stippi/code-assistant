//! Registering MCP tools in a `ToolRegistry`.
//!
//! `register_mcp_tools` is the whole client mode from the embedder's point of
//! view: connect to every enabled server, list its tools, wrap and register
//! the enabled ones. A server offering resources is also left with the
//! registry, in its [`McpResourceServers`] extension. A server that fails to
//! start contributes an error status instead of tools.

use crate::client::{McpServerConnection, Renewal};
use crate::config::{McpServerConfig, McpServersConfig};
use crate::resources::{McpResourceServers, ResourceCatalog, ResourceServer};
use crate::tool::McpTool;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::future::join_all;
use rmcp::model::Tool as McpToolDescriptor;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tools_core::registry::ToolRegistry;

/// Supplies (and typically caches) live [`McpServerConnection`]s for
/// [`register_mcp_tools_pooled`]. Implementors return a shared connection —
/// reusing an already-open one when possible — so registering a server's
/// tools a second time (e.g. rebuilding the registry for another project)
/// does not relaunch its child process.
#[async_trait]
pub trait ConnectionProvider: Send + Sync {
    async fn get_or_connect(
        &self,
        name: &str,
        config: &McpServerConfig,
    ) -> Result<Arc<McpServerConnection>>;

    /// How a server fared in [`register_mcp_tools_pooled`], called once per
    /// server after its connect and listing: the registry names of the tools
    /// it contributed, or the error that prevented it (an
    /// [`crate::AuthorizationRequired`] stays downcastable). Does nothing by
    /// default.
    fn registered(
        &self,
        _name: &str,
        _config: &McpServerConfig,
        _outcome: Result<&[String], &anyhow::Error>,
    ) {
    }
}

/// Capability tag carried by every MCP-backed tool.
pub const MCP_CAPABILITY: &str = "mcp";

/// The per-server scope tag (`scope:mcp-<server>`), usable for additive
/// scope selection by embedders.
pub fn server_scope_capability(server: &str) -> String {
    format!("scope:mcp-{}", crate::naming::sanitize(server))
}

/// Outcome of connecting one configured server: the registry names of the
/// tools it contributed, or the error that prevented it.
#[derive(Debug)]
pub struct McpServerStatus {
    pub server: String,
    pub result: Result<Vec<String>, String>,
}

/// Connect to all enabled servers in `config` and register their enabled
/// tools. Every registered tool carries [`MCP_CAPABILITY`], its server's
/// scope tag, and the given extra capability tags (the embedder's scope
/// vocabulary, e.g. `scope:agent`).
///
/// Connections are made without OAuth credentials, so this simple path
/// supports stdio and static-header servers; an HTTP server that requires
/// interactive OAuth reports an [`crate::AuthorizationRequired`] status and
/// contributes no tools. Embedders that persist OAuth tokens should use
/// [`register_mcp_tools_pooled`] with a [`ConnectionProvider`] that threads a
/// credential store.
pub async fn register_mcp_tools(
    registry: &mut ToolRegistry,
    config: &McpServersConfig,
    extra_capabilities: &[&'static str],
) -> Vec<McpServerStatus> {
    let servers: Vec<_> = config.enabled_servers().collect();
    let discovered = join_all(servers.iter().map(|(name, server_config)| async move {
        let connection = McpServerConnection::connect(name, server_config, None).await?;
        discover(Arc::new(connection)).await
    }))
    .await;
    register_discovered(
        registry,
        servers,
        discovered,
        extra_capabilities,
        |_, _, _| {},
    )
}

/// Like [`register_mcp_tools`], but obtains each server's connection from a
/// [`ConnectionProvider`] instead of always connecting fresh. Lets an embedder
/// pool connections across registry rebuilds so servers shared between builds
/// (e.g. the global `mcp-servers.json` set, unchanged when only a project's
/// local config differs) stay connected rather than being relaunched.
pub async fn register_mcp_tools_pooled(
    registry: &mut ToolRegistry,
    config: &McpServersConfig,
    extra_capabilities: &[&'static str],
    provider: &dyn ConnectionProvider,
) -> Vec<McpServerStatus> {
    let servers: Vec<_> = config.enabled_servers().collect();
    let discovered = join_all(servers.iter().map(|(name, server_config)| async move {
        discover(provider.get_or_connect(name, server_config).await?).await
    }))
    .await;
    register_discovered(
        registry,
        servers,
        discovered,
        extra_capabilities,
        |name, config, outcome| provider.registered(name, config, outcome),
    )
}

/// A connected server, the tools it offers and, when it offers resources,
/// what it listed of them.
struct Discovered {
    connection: Arc<McpServerConnection>,
    descriptors: Vec<McpToolDescriptor>,
    resources: Option<ResourceCatalog>,
}

/// How long registration waits for a server's resource listing. The catalog
/// only feeds the system prompt; without it the resources are still
/// readable, and `list_files` lists them again (with the full timeout).
const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);

/// List a server's tools and, alongside, its resources. Neither listing
/// renews an expired login: registries are built for sessions that may have
/// the server switched off.
async fn discover(connection: Arc<McpServerConnection>) -> Result<Discovered> {
    let catalog = async {
        if !connection.supports_resources() {
            return None;
        }
        // A failed listing still offers the server's resources: reading may
        // work, and listing again reports the error when the model asks.
        let listing = ResourceCatalog::discover_with(&connection, Renewal::Never);
        let catalog = tokio::time::timeout(CATALOG_TIMEOUT, listing)
            .await
            .unwrap_or_else(|_elapsed| Err(anyhow!("no answer within {CATALOG_TIMEOUT:?}")))
            .inspect_err(|error| {
                tracing::warn!(server = connection.name(), "listing resources: {error:#}")
            })
            .unwrap_or_default();
        Some(catalog)
    };
    let (descriptors, resources) = tokio::join!(connection.list_tools(), catalog);
    Ok(Discovered {
        descriptors: descriptors?,
        connection,
        resources,
    })
}

/// Register what the servers offered, in configuration order, so the
/// registry does not depend on which server answered first. Connecting and
/// listing run concurrently beforehand: they are network round trips or
/// process launches, and done one after another they add up to seconds.
/// `report` learns each server's outcome.
fn register_discovered(
    registry: &mut ToolRegistry,
    servers: Vec<(&String, &McpServerConfig)>,
    discovered: Vec<Result<Discovered>>,
    extra_capabilities: &[&'static str],
    report: impl Fn(&str, &McpServerConfig, Result<&[String], &anyhow::Error>),
) -> Vec<McpServerStatus> {
    servers
        .into_iter()
        .zip(discovered)
        .map(|((name, server_config), result)| {
            let result = result.map(|discovered| {
                register_tools(registry, discovered, server_config, extra_capabilities)
            });
            report(name, server_config, result.as_deref());
            McpServerStatus {
                server: name.clone(),
                result: result.map_err(|error| format!("{error:#}")),
            }
        })
        .collect()
}

/// Register the enabled tools of an already-connected server. Split out so
/// tests (and embedders with custom transports) can pass their own
/// connection.
pub async fn register_connection_tools(
    registry: &mut ToolRegistry,
    connection: Arc<McpServerConnection>,
    config: &McpServerConfig,
    extra_capabilities: &[&'static str],
) -> Result<Vec<String>> {
    Ok(register_tools(
        registry,
        discover(connection).await?,
        config,
        extra_capabilities,
    ))
}

fn register_tools(
    registry: &mut ToolRegistry,
    discovered: Discovered,
    config: &McpServerConfig,
    extra_capabilities: &[&'static str],
) -> Vec<String> {
    let Discovered {
        connection,
        descriptors,
        resources,
    } = discovered;
    let mut registered = Vec::new();
    for descriptor in descriptors {
        if !config.is_tool_enabled(&descriptor.name) {
            continue;
        }
        let capabilities = capabilities_for(connection.name(), extra_capabilities);
        let tool = McpTool::new(connection.clone(), &descriptor, capabilities);
        registered.push(tool.registry_name().to_string());
        registry.register(Box::new(tool));
    }
    if let Some(catalog) = resources {
        registry
            .extension_mut::<McpResourceServers>()
            .insert(ResourceServer {
                connection: connection.clone(),
                catalog,
            });
    }
    tracing::info!(
        server = connection.name(),
        tools = registered.len(),
        "registered MCP tools"
    );
    registered
}

fn capabilities_for(server: &str, extra: &[&'static str]) -> Vec<Cow<'static, str>> {
    let mut capabilities: Vec<Cow<'static, str>> = Vec::with_capacity(extra.len() + 2);
    capabilities.push(Cow::Borrowed(MCP_CAPABILITY));
    capabilities.push(Cow::Owned(server_scope_capability(server)));
    capabilities.extend(extra.iter().map(|tag| Cow::Borrowed(*tag)));
    capabilities
}

/// A tool discovered on a server, reduced to what a configuration UI needs.
#[derive(Debug, Clone)]
pub struct DiscoveredTool {
    pub name: String,
    pub description: String,
}

/// Connect to a server, list everything it offers (ignoring the tool
/// filter), and shut the connection down again. For configuration UIs.
/// Reuses OAuth tokens from `credentials` for an HTTP server; pass `None`
/// when there is nothing to authenticate with (stdio, or a static-header
/// server). An HTTP server that still needs authorization fails with
/// [`crate::AuthorizationRequired`], which a UI can turn into an
/// "Authenticate" action.
pub async fn discover_tools(
    server_name: &str,
    config: &McpServerConfig,
    credentials: Option<std::sync::Arc<dyn crate::CredentialStore>>,
) -> Result<Vec<DiscoveredTool>> {
    let connection = McpServerConnection::connect(server_name, config, credentials).await?;
    let descriptors = connection.list_tools().await?;
    let _ = connection.shutdown().await;
    Ok(descriptors
        .into_iter()
        .map(|descriptor| DiscoveredTool {
            name: descriptor.name.to_string(),
            description: descriptor
                .description
                .as_deref()
                .unwrap_or_default()
                .to_string(),
        })
        .collect())
}
