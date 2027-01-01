use plugin_toolkit::anyhow::{Result, anyhow};
use plugin_toolkit::contract::config::OrcaEnv;
use plugin_toolkit::instances::{InstanceConfig, PluginInstance, instances};
use plugin_toolkit::secrets::get_required;
use plugin_toolkit::tool_manifest::minimal_ctx;
use serde::Deserialize;

use crate::{Client, Config};

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct DockgeInstance {
    pub base_url: String,
    pub username: String,
}

impl InstanceConfig for DockgeInstance {
    const PLUGIN: &'static str = "dockge";
}

pub(crate) type Instance = PluginInstance<DockgeInstance>;

pub(crate) fn enabled() -> Result<Vec<Instance>> {
    let mut ctx = minimal_ctx(OrcaEnv::default());
    ctx.set_plugin_principal(DockgeInstance::PLUGIN);
    Ok(instances::<DockgeInstance>(&ctx)?
        .into_iter()
        .filter(|i| i.enabled)
        .collect())
}

pub(crate) fn client(instance: &Instance) -> Result<Client> {
    let decl = instance
        .secrets
        .get("password")
        .ok_or_else(|| anyhow!("instance `{}` has no `password` secret", instance.name))?;
    let password = get_required(&decl.path.to_string())?;
    Ok(Client::new(Config::new(
        &instance.config.base_url,
        &instance.config.username,
        password.expose_secret().as_str(),
    )))
}

pub(crate) fn make_client(name: &str) -> Result<Client> {
    let instance = enabled()?
        .into_iter()
        .find(|i| i.name == name)
        .ok_or_else(|| anyhow!("no enabled dockge instance named `{name}`"))?;
    client(&instance)
}
