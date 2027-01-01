plugin_toolkit::instrument::bootstrap!();

use plugin_toolkit::plugin::PluginServer;

fn main() -> plugin_toolkit::anyhow::Result<()> {
    PluginServer::named("dockge", plugin_toolkit::plugin_version!())
        .unit(dockge::unit_provider::DockgeUnitProvider::new())
        .topology(dockge::topology::DockgeTopology)
        .service(dockge::DockgeBackend::new("dockge"))
        .instance_config::<dockge::instance::DockgeInstance>()
        .serve()
}
