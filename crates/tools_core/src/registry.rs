use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::HashMap;

use indexmap::IndexMap;

use crate::dyn_tool::{AnyOutput, DynTool};
use crate::spec::{AnnotatedToolDefinition, ToolSpec};
use crate::tool::ToolContext;

/// Registry holding a set of tools, keyed by name, in the order they were
/// registered. That order reaches the model and is part of the prefix prompt
/// caches key on, so it must not change from one registry to the next.
///
/// Selection is expressed through capability tags (see
/// [`crate::spec::ToolSpec::capabilities`]); the registry itself knows
/// nothing about application-specific scopes.
///
/// Tool sources may also leave typed *extensions* with the registry: data
/// that belongs to the tool set it built (e.g. the live connections behind
/// its tools) and travels wherever the registry goes.
pub struct ToolRegistry {
    tools: IndexMap<String, Box<dyn DynTool>>,
    extensions: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl ToolRegistry {
    /// Create a new empty registry
    pub fn new() -> Self {
        Self {
            tools: IndexMap::new(),
            extensions: HashMap::new(),
        }
    }

    /// The extension of type `T`, if one was left with the registry.
    pub fn extension<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.extensions
            .get(&TypeId::of::<T>())
            .and_then(|extension| extension.downcast_ref())
    }

    /// The extension of type `T`, created with its default first if absent.
    pub fn extension_mut<T: Any + Send + Sync + Default>(&mut self) -> &mut T {
        self.extensions
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(T::default()))
            .downcast_mut()
            .expect("extensions are keyed by their type")
    }

    /// Register a tool in the registry; one of the same name is replaced in
    /// its place.
    pub fn register(&mut self, tool: Box<dyn DynTool>) {
        self.tools.insert(tool.spec().name.to_string(), tool);
    }

    /// Add a capability tag to the named tool, e.g. to mark it as part of a
    /// group a consumer switches on and off as a whole. Unknown names are
    /// ignored.
    pub fn add_capability(&mut self, tool_name: &str, capability: impl Into<Cow<'static, str>>) {
        if let Some((index, name, inner)) = self.tools.shift_remove_full(tool_name) {
            let tagged = Tagged {
                inner,
                capability: capability.into(),
            };
            self.tools.shift_insert(index, name, Box::new(tagged));
        }
    }

    /// The names of all registered tools, in the order they were registered.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    /// Get a tool by name
    pub fn get(&self, name: &str) -> Option<&dyn DynTool> {
        self.tools.get(name).map(|boxed| boxed.as_ref())
    }

    /// Check if the named tool carries the given capability tag.
    /// Unknown tools have no capabilities.
    pub fn tool_has_capability(&self, tool_name: &str, capability: &str) -> bool {
        self.tools
            .get(tool_name)
            .map(|tool| tool.spec().has_capability(capability))
            .unwrap_or(false)
    }

    /// A shareable predicate over [`Self::is_tool_hidden`] for the given
    /// capability tag. Lets UI-layer consumers check hidden-ness without
    /// referencing the registry.
    pub fn hidden_tools(
        self: &std::sync::Arc<Self>,
        capability: &str,
    ) -> std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync> {
        let registry = self.clone();
        let capability = capability.to_string();
        std::sync::Arc::new(move |name| registry.is_tool_hidden(name, &capability))
    }

    /// Check if a tool carrying the given capability tag is hidden
    pub fn is_tool_hidden(&self, tool_name: &str, capability: &str) -> bool {
        self.tools
            .values()
            .filter(|tool| tool.spec().has_capability(capability))
            .find(|tool| tool.spec().name == tool_name)
            .map(|tool| tool.spec().hidden)
            .unwrap_or(false)
    }

    /// Get the definitions of all tools carrying the given capability tag
    pub fn get_tool_definitions_with_capability(
        &self,
        capability: &str,
    ) -> Vec<AnnotatedToolDefinition> {
        self.tools
            .values()
            .filter(|tool| tool.spec().has_capability(capability))
            .map(|tool| {
                let spec = tool.spec();
                AnnotatedToolDefinition {
                    name: spec.name.to_string(),
                    description: spec.description.to_string(),
                    parameters: spec.parameters_schema.clone(),
                    annotations: spec.annotations.clone(),
                    defer_loading: spec.has_capability(crate::spec::capabilities::DEFERRABLE),
                }
            })
            .collect()
    }

    /// Like [`Self::get_tool_definitions_with_capability`], but omits tools
    /// that also carry any capability tag in `excluded`. Used to hide specific
    /// MCP servers (each tool tagged `scope:mcp-<server>`) from a session
    /// without mutating the shared registry.
    pub fn get_tool_definitions_with_capability_excluding(
        &self,
        capability: &str,
        excluded: &[String],
    ) -> Vec<AnnotatedToolDefinition> {
        self.tools
            .values()
            .filter(|tool| tool.spec().has_capability(capability))
            .filter(|tool| !excluded.iter().any(|cap| tool.spec().has_capability(cap)))
            .map(|tool| {
                let spec = tool.spec();
                AnnotatedToolDefinition {
                    name: spec.name.to_string(),
                    description: spec.description.to_string(),
                    parameters: spec.parameters_schema.clone(),
                    annotations: spec.annotations.clone(),
                    defer_loading: spec.has_capability(crate::spec::capabilities::DEFERRABLE),
                }
            })
            .collect()
    }
}

/// A registered tool with one more capability tag (see
/// [`ToolRegistry::add_capability`]).
struct Tagged {
    inner: Box<dyn DynTool>,
    capability: Cow<'static, str>,
}

#[async_trait::async_trait]
impl DynTool for Tagged {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.inner.spec();
        spec.capabilities.push(self.capability.clone());
        spec
    }

    async fn invoke<'a>(
        &self,
        context: &mut ToolContext<'a>,
        params: &mut serde_json::Value,
    ) -> anyhow::Result<Box<dyn AnyOutput>> {
        self.inner.invoke(context, params).await
    }

    fn deserialize_output(&self, json: serde_json::Value) -> anyhow::Result<Box<dyn AnyOutput>> {
        self.inner.deserialize_output(json)
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::Value;

    struct FakeTool {
        name: &'static str,
        tags: &'static [&'static str],
    }

    #[async_trait]
    impl DynTool for FakeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test".into(),
                parameters_schema: serde_json::json!({"type": "object"}),
                annotations: None,
                capabilities: ToolSpec::capabilities(self.tags),
                multiline_params: &[],
                hidden: false,
                title_template: None,
            }
        }
        async fn invoke<'a>(
            &self,
            _: &mut ToolContext<'a>,
            _: &mut Value,
        ) -> anyhow::Result<Box<dyn AnyOutput>> {
            unreachable!("not exercised in these tests")
        }
        fn deserialize_output(&self, _: Value) -> anyhow::Result<Box<dyn AnyOutput>> {
            unreachable!("not exercised in these tests")
        }
    }

    fn tool(name: &'static str, tags: &'static [&'static str]) -> Box<dyn DynTool> {
        Box::new(FakeTool { name, tags })
    }

    #[test]
    fn excluding_drops_tools_carrying_an_excluded_tag() {
        let mut registry = ToolRegistry::new();
        registry.register(tool("mcp__a__x", &["scope:agent", "scope:mcp-a"]));
        registry.register(tool("mcp__b__y", &["scope:agent", "scope:mcp-b"]));
        registry.register(tool("edit", &["scope:agent"]));

        assert_eq!(
            registry
                .get_tool_definitions_with_capability("scope:agent")
                .len(),
            3
        );

        let filtered = registry
            .get_tool_definitions_with_capability_excluding("scope:agent", &["scope:mcp-a".into()]);
        let names: Vec<&str> = filtered.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"mcp__b__y"));
        assert!(names.contains(&"edit"));
        assert!(
            !names.contains(&"mcp__a__x"),
            "the excluded server's tool must be dropped"
        );
    }

    #[test]
    fn excluding_empty_matches_plain_and_respects_capability() {
        let mut registry = ToolRegistry::new();
        registry.register(tool("edit", &["scope:agent"]));
        registry.register(tool("peek", &["scope:subagent"]));

        let filtered = registry.get_tool_definitions_with_capability_excluding("scope:agent", &[]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "edit");
    }

    #[test]
    fn an_added_capability_selects_the_tool() {
        let mut registry = ToolRegistry::new();
        registry.register(tool("browser_navigate", &["scope:agent"]));
        registry.register(tool("edit", &["scope:agent"]));
        registry.add_capability("browser_navigate", "toolset:browser");
        registry.add_capability("missing", "toolset:browser");

        assert!(registry.tool_has_capability("browser_navigate", "toolset:browser"));
        assert!(registry.tool_has_capability("browser_navigate", "scope:agent"));
        let filtered = registry.get_tool_definitions_with_capability_excluding(
            "scope:agent",
            &["toolset:browser".into()],
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "edit");
    }

    #[test]
    fn tools_keep_the_order_they_were_registered_in() {
        let names = [
            "zeta", "alpha", "mid", "beta", "omega", "gamma", "delta", "eta",
        ];
        let mut registry = ToolRegistry::new();
        for name in names {
            registry.register(tool(name, &["scope:agent"]));
        }
        let listed = |registry: &ToolRegistry| -> Vec<String> {
            registry
                .get_tool_definitions_with_capability("scope:agent")
                .into_iter()
                .map(|definition| definition.name)
                .collect()
        };
        assert_eq!(listed(&registry), names);
        assert_eq!(registry.names().collect::<Vec<_>>(), names);

        // Neither a further tag nor a replacement moves a tool.
        registry.add_capability("alpha", "toolset:x");
        registry.register(tool("mid", &["scope:agent"]));
        assert_eq!(listed(&registry), names);
        let excluding = registry
            .get_tool_definitions_with_capability_excluding("scope:agent", &["toolset:x".into()]);
        assert_eq!(excluding[0].name, "zeta");
        assert_eq!(excluding[1].name, "mid", "a filter keeps the rest in order");
    }
}
