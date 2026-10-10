//! What the docker engine behind a dockge endpoint already holds, so the
//! ownership labeller never claims a volume or network it did not create.
//!
//! dockge cannot see the engine. The docker plugin can, and the production
//! [`OrcaToolEngine`] reaches it through orca's plugin `tool.call` (orca#794).
//! Until core exposes that capability it has no answer, and deploys assume
//! new resources (the dry run says so per resource).

use plugin_toolkit::anyhow::{Result, anyhow};

use crate::ownership::EngineResources;

/// The docker plugin tool answering with every volume and network name on
/// the engine of the host it runs on.
pub const ENGINE_RESOURCES_TOOL: &str = "docker.engine_resources";

pub(crate) trait EngineView {
    /// Volume and network names on the engine dockge `endpoint` deploys to;
    /// `None` when there is no way to ask.
    async fn resources(&self, endpoint: &str) -> Result<Option<EngineResources>>;
}

/// Calls [`ENGINE_RESOURCES_TOOL`] on the docker host behind the endpoint.
pub(crate) struct OrcaToolEngine;

impl EngineView for OrcaToolEngine {
    async fn resources(&self, _endpoint: &str) -> Result<Option<EngineResources>> {
        Ok(None)
    }
}

/// `{"volumes": [...], "networks": [...]}` from the docker tool.
pub fn parse(value: &plugin_toolkit::serde_json::Value) -> Result<EngineResources> {
    let names = |key: &str| -> Result<_> {
        value[key]
            .as_array()
            .ok_or_else(|| anyhow!("{ENGINE_RESOURCES_TOOL}: '{key}' is not a list"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("{ENGINE_RESOURCES_TOOL}: '{key}' holds a non-string"))
            })
            .collect()
    };
    Ok(EngineResources {
        volumes: names("volumes")?,
        networks: names("networks")?,
    })
}

/// The engine's resources, or `None`; a failed lookup adds why to `notes`.
pub(crate) async fn lookup(
    engine: &impl EngineView,
    endpoint: &str,
    notes: &mut Vec<String>,
) -> Option<EngineResources> {
    match engine.resources(endpoint).await {
        Ok(r) => r,
        Err(e) => {
            notes.push(format!("{e:#}"));
            None
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use plugin_toolkit::serde_json::json;

    pub(crate) struct FakeEngine(pub Result<Option<EngineResources>, String>);

    impl EngineView for FakeEngine {
        async fn resources(&self, _endpoint: &str) -> Result<Option<EngineResources>> {
            self.0.clone().map_err(|e| anyhow!(e))
        }
    }

    #[test]
    fn parses_the_tool_answer() {
        let r = parse(&json!({"volumes": ["media_data"], "networks": ["media_default", "bridge"]}))
            .unwrap();
        assert!(r.volumes.contains("media_data"));
        assert_eq!(r.networks.len(), 2);
        assert!(parse(&json!({"volumes": "x", "networks": []})).is_err());
        assert!(parse(&json!({"volumes": [1], "networks": []})).is_err());
    }

    #[tokio::test]
    async fn lookup_returns_resources_or_notes_why_not() {
        let mut notes = Vec::new();
        let ok = FakeEngine(Ok(Some(EngineResources::default())));
        assert!(lookup(&ok, "e", &mut notes).await.is_some());
        assert!(lookup(&OrcaToolEngine, "e", &mut notes).await.is_none());
        assert!(
            notes.is_empty(),
            "no way to ask is not a failure: {notes:?}"
        );
        let down = FakeEngine(Err("engine unreachable".into()));
        assert!(lookup(&down, "e", &mut notes).await.is_none());
        assert_eq!(notes, ["engine unreachable"]);
    }
}
