#![allow(clippy::disallowed_types)]

use plugin_toolkit::anyhow::Result;
use plugin_toolkit::contract::TopologyClaim;
use plugin_toolkit::contract::topology::TopologyCollector;

use crate::instance;

const PROVIDER: &str = "dockge";

pub struct DockgeTopology;

#[plugin_toolkit::async_trait::async_trait]
impl TopologyCollector for DockgeTopology {
    fn name(&self) -> &str {
        PROVIDER
    }

    async fn collect_claims(&self) -> Result<Vec<TopologyClaim>> {
        collect_claims().await
    }
}
const KIND: &str = "stack";

pub async fn collect_claims() -> Result<Vec<TopologyClaim>> {
    let mut claims = Vec::new();
    for row in instance::enabled()? {
        let ep = &row.name;
        let client = match instance::client(&row) {
            Ok(c) => c,
            Err(e) => {
                plugin_toolkit::tracing::warn!("dockge topology endpoint {ep}: {e}");
                continue;
            }
        };
        let runs_on = runs_on_from_base_url(&row.config.base_url);
        let listed = match client.connect().await {
            Ok(session) => session.list_stacks().await,
            Err(e) => Err(e),
        };
        match listed {
            Ok(list) => {
                if let Some(obj) = list.as_object() {
                    for name in obj.keys() {
                        claims.push(TopologyClaim {
                            kind: KIND.to_string(),
                            id: name.clone(),
                            name: name.clone(),
                            macs: Vec::new(),
                            provider: PROVIDER.to_string(),
                            provider_instance: ep.clone(),
                            runs_on: runs_on.clone(),
                            service_identity: stack_service_identity(runs_on.as_deref(), name),
                            ..Default::default()
                        });
                    }
                }
            }
            Err(e) => {
                plugin_toolkit::tracing::warn!("dockge topology endpoint {ep} list_stacks: {e}");
            }
        }
    }
    Ok(claims)
}

const STACKS_ROOT: &str = "/opt/stacks";

fn stack_service_identity(host: Option<&str>, name: &str) -> Option<String> {
    let working_dir = format!("{STACKS_ROOT}/{name}");
    let host_scope = host.unwrap_or_else(|| plugin_toolkit::containers::local_hostname());
    TopologyClaim::normalize_service_identity(host_scope, Some(&working_dir), Some(name))
}

fn runs_on_from_base_url(base_url: &str) -> Option<String> {
    let rest = base_url
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(base_url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(stripped)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    let host = host.trim();
    if host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
    {
        return None;
    }
    Some(host.to_string())
}

#[cfg(test)]
mod tests {
    use super::{runs_on_from_base_url, stack_service_identity};
    use plugin_toolkit::contract::TopologyClaim;

    #[test]
    fn service_identity_matches_normalized_opt_stacks_form() {
        let got = stack_service_identity(Some("freyr"), "arr");
        let docker_equiv = TopologyClaim::normalize_service_identity(
            "freyr",
            Some("/opt/stacks/arr"),
            Some("arr"),
        );
        assert_eq!(got, docker_equiv);
        assert_eq!(got.as_deref(), Some("freyr\u{1f}/opt/stacks/arr"));
    }

    #[test]
    fn service_identity_colocated_host_uses_local_hostname() {
        let host = plugin_toolkit::containers::local_hostname();
        let got = stack_service_identity(None, "media");
        let docker_equiv = TopologyClaim::normalize_service_identity(
            host,
            Some("/opt/stacks/media"),
            Some("media"),
        );
        assert_eq!(got, docker_equiv);
        assert_eq!(
            got.as_deref(),
            Some(format!("{}\u{1f}/opt/stacks/media", host.to_ascii_lowercase()).as_str())
        );
        assert!(!got.as_deref().unwrap().starts_with('\u{1f}'));
    }

    #[test]
    fn loopback_hosts_yield_none() {
        assert_eq!(runs_on_from_base_url("http://localhost:5001"), None);
        assert_eq!(runs_on_from_base_url("http://127.0.0.1:5001"), None);
        assert_eq!(runs_on_from_base_url("http://[::1]:5001"), None);
    }

    #[test]
    fn remote_hostname_and_ip_extracted() {
        assert_eq!(
            runs_on_from_base_url("http://freyr:5001"),
            Some("freyr".to_string())
        );
        assert_eq!(
            runs_on_from_base_url("https://192.0.2.15:5001/"),
            Some("192.0.2.15".to_string())
        );
        assert_eq!(
            runs_on_from_base_url("http://user:pass@baldur:5001"),
            Some("baldur".to_string())
        );
    }
}
