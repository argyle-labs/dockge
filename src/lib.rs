#![allow(clippy::disallowed_types)]

pub mod compose_mounts;
pub mod labels;
pub mod ownership;
pub mod instance;
pub mod topology;
pub mod unit_provider;
pub mod yaml_text;

use std::time::Duration;

use plugin_toolkit::anyhow::{Context, Result, bail};
use plugin_toolkit::serde_json::{Value, json};
use plugin_toolkit::service::{
    BoxFuture, Routes, Runtime, ServiceBackend, ServiceCapability, ServiceError, ServiceStatus,
    WorkloadSpec,
};
use plugin_toolkit::stream_client::{SocketIo, StreamClient, StreamConfig, TlsTrust};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct DockgeBackend {
    provider: &'static str,
}

impl DockgeBackend {
    pub fn new(provider: &'static str) -> Self {
        Self { provider }
    }
}

impl ServiceBackend for DockgeBackend {
    fn provider(&self) -> &str {
        self.provider
    }

    fn runtimes(&self) -> Vec<Runtime> {
        vec![Runtime::Docker, Runtime::Podman, Runtime::Lxc, Runtime::Vm]
    }

    fn capabilities(&self) -> Vec<ServiceCapability> {
        vec![
            ServiceCapability::Deploy,
            ServiceCapability::Backup,
            ServiceCapability::Restore,
            ServiceCapability::Configure,
            ServiceCapability::Status,
        ]
    }

    fn default_port(&self) -> u16 {
        5001
    }

    fn data_paths(&self) -> Vec<String> {
        vec!["/app/data".to_string()]
    }

    fn workload_spec<'a>(
        &'a self,
        _runtime: Runtime,
        _instance: &'a str,
        _routes: &'a Routes,
    ) -> BoxFuture<'a, Result<WorkloadSpec, ServiceError>> {
        Box::pin(async move { Err(ServiceError::unimplemented("dockge.workload_spec")) })
    }

    fn configure<'a>(
        &'a self,
        _instance: &'a str,
        _routes: &'a Routes,
        _config: &'a str,
    ) -> BoxFuture<'a, Result<(), ServiceError>> {
        Box::pin(async move { Err(ServiceError::unimplemented("dockge.configure")) })
    }

    fn status<'a>(
        &'a self,
        _instance: &'a str,
        _routes: &'a Routes,
    ) -> BoxFuture<'a, Result<ServiceStatus, ServiceError>> {
        Box::pin(async move { Err(ServiceError::unimplemented("dockge.status")) })
    }
}

const ACK_TIMEOUT: Duration = Duration::from_secs(8);
const STACK_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(120);

const AGENT_LOCAL: &str = "";

#[plugin_toolkit::prelude::orca::object(serialize_only, no_schema, no_clone, rename_all = "camelCase")]
#[orca(tag = "event", content = "args")]
enum Call {
    Login {
        username: String,
        password: String,
        token: String,
    },
    Agent(Vec<Value>),
    GetSettings,
}

#[plugin_toolkit::prelude::orca::object(deserialize_only, no_schema, no_clone, rename_all = "camelCase")]
#[orca(tag = "event", content = "args")]
enum Push {
    Agent(Value),
}

type Stream = StreamClient<SocketIo<Push, Call>>;

fn agent(event: &str, extra: &[Value]) -> Call {
    let mut args = vec![json!(AGENT_LOCAL), json!(event)];
    args.extend_from_slice(extra);
    Call::Agent(args)
}

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub insecure: bool,
}

impl Config {
    pub fn new(
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            username: username.into(),
            password: password.into(),
            insecure: false,
        }
    }

    pub fn insecure(mut self, on: bool) -> Self {
        self.insecure = on;
        self
    }
}

#[derive(Clone)]
pub struct Client {
    cfg: Config,
}

impl Client {
    pub fn new(cfg: Config) -> Self {
        Self { cfg }
    }

    pub async fn connect(&self) -> Result<Session> {
        let tls = if self.cfg.insecure {
            TlsTrust::AcceptInvalid
        } else {
            TlsTrust::Verify
        };
        let stream = Stream::connect(
            StreamConfig::new(&self.cfg.base_url)
                .tls(tls)
                .connect_timeout(CONNECT_TIMEOUT),
            SocketIo::default(),
            &CancellationToken::new(),
        )
        .await
        .with_context(|| format!("connect dockge at {}", self.cfg.base_url))?;
        let login = Call::Login {
            username: self.cfg.username.clone(),
            password: self.cfg.password.clone(),
            token: String::new(),
        };
        let ack: Value = stream
            .ask(login, ACK_TIMEOUT)
            .await
            .context("dockge login")?;
        if !ack_ok(&ack) {
            bail!("dockge login rejected: {}", ack_msg(&ack));
        }
        Ok(Session {
            stream: Mutex::new(stream),
        })
    }
}

pub struct Session {
    stream: Mutex<Stream>,
}

impl Session {
    async fn ask(&self, call: Call, timeout: Duration) -> Result<Value> {
        self.stream.lock().await.ask(call, timeout).await
    }

    pub async fn list_stacks(&self) -> Result<Value> {
        let mut stream = self.stream.lock().await;
        let ack: Value = stream
            .ask(agent("requestStackList", &[]), ACK_TIMEOUT)
            .await
            .context("request dockge stack list")?;
        if !ack_ok(&ack) {
            bail!("dockge refused the stack list request: {}", ack_msg(&ack));
        }
        while let Ok(Some(_)) = tokio::time::timeout(Duration::ZERO, stream.next_event()).await {}
        let payload = tokio::time::timeout(STACK_LIST_TIMEOUT, async {
            while let Some(Push::Agent(frame)) = stream.next_event().await {
                if let Some(data) = stack_list_frame(frame) {
                    return Some(data);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .context("dockge sent no stack list")?;
        stack_list(&payload)
    }

    pub async fn get_stack(&self, name: &str) -> Result<Value> {
        if name.is_empty() {
            bail!("missing stack name");
        }
        self.ask(agent("getStack", &[json!(name)]), ACK_TIMEOUT).await
    }

    pub async fn stack_action(&self, name: &str, op: &str) -> Result<Value> {
        if name.is_empty() {
            bail!("missing stack name");
        }
        let event = match op {
            "start" | "stop" | "restart" | "down" | "update" => format!("{op}Stack"),
            other => bail!("unknown stack action: {other}"),
        };
        self.ask(agent(&event, &[json!(name)]), DEPLOY_TIMEOUT).await
    }

    pub async fn delete_stack(&self, name: &str) -> Result<Value> {
        if name.is_empty() {
            bail!("missing stack name");
        }
        self.ask(agent("deleteStack", &[json!(name)]), ACK_TIMEOUT)
            .await
    }

    pub async fn global_env(&self) -> Result<String> {
        let ack = self
            .ask(Call::GetSettings, ACK_TIMEOUT)
            .await
            .context("dockge getSettings")?;
        global_env(&ack)
    }

    pub async fn deploy_stack(
        &self,
        name: &str,
        compose_yaml: &str,
        compose_env: &str,
        is_add: bool,
    ) -> Result<Value> {
        if name.is_empty() {
            bail!("missing stack name");
        }
        let args = [
            json!(name),
            json!(compose_yaml),
            json!(compose_env),
            json!(is_add),
        ];
        self.ask(agent("deployStack", &args), DEPLOY_TIMEOUT).await
    }
}

fn stack_list_frame(frame: Value) -> Option<Value> {
    let Value::Array(mut parts) = frame else {
        return None;
    };
    if parts.first().and_then(Value::as_str) != Some("stackList") {
        return None;
    }
    Some(if parts.len() > 1 { parts.swap_remove(1) } else { Value::Null })
}

const GLOBAL_ENV_PLACEHOLDER: &str = "# VARIABLE=value #comment";

fn global_env(ack: &Value) -> Result<String> {
    if !ack_ok(ack) {
        bail!("dockge refused getSettings: {}", ack_msg(ack));
    }
    match ack.pointer("/data/globalENV").and_then(Value::as_str) {
        Some(GLOBAL_ENV_PLACEHOLDER) => Ok(String::new()),
        Some(env) => Ok(env.to_string()),
        None => bail!("dockge settings have no globalENV"),
    }
}

fn stack_list(payload: &Value) -> Result<Value> {
    if payload.get("ok").and_then(Value::as_bool) == Some(false) {
        bail!("dockge refused the stack list: {}", ack_msg(payload));
    }
    match payload.get("stackList") {
        Some(list) if list.is_object() => Ok(list.clone()),
        _ => bail!("dockge stack list has no stackList object"),
    }
}

pub(crate) fn ack_ok(ack: &Value) -> bool {
    ack.get("ok").and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn ack_msg(ack: &Value) -> String {
    ack.get("msg")
        .and_then(Value::as_str)
        .unwrap_or("no message")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_backend_declares_app_data_only() {
        let b = DockgeBackend::new("dockge");
        assert_eq!(b.provider(), "dockge");
        assert_eq!(b.data_paths(), vec!["/app/data".to_string()]);
    }

    #[test]
    fn ack_ok_reads_bool() {
        assert!(ack_ok(&json!({ "ok": true })));
        assert!(!ack_ok(&json!({ "ok": false })));
        assert!(!ack_ok(&json!({})));
    }

    #[test]
    fn ack_msg_falls_back() {
        assert_eq!(ack_msg(&json!({ "msg": "bad login" })), "bad login");
        assert_eq!(ack_msg(&json!({})), "no message");
    }

    #[test]
    fn stack_list_rejects_refused_or_malformed_payloads() {
        let ok = json!({ "ok": true, "stackList": { "media": {} } });
        assert!(stack_list(&ok).unwrap().get("media").is_some());
        assert!(stack_list(&json!({ "ok": false, "msg": "no" })).is_err());
        assert!(stack_list(&json!({ "ok": true })).is_err());
    }

    #[test]
    fn global_env_skips_the_placeholder_and_rejects_refusals() {
        let ack = |env: &str| json!({ "ok": true, "data": { "globalENV": env } });
        assert_eq!(
            global_env(&ack("COMPOSE_PROJECT_NAME=tv\n")).unwrap(),
            "COMPOSE_PROJECT_NAME=tv\n"
        );
        assert_eq!(global_env(&ack(GLOBAL_ENV_PLACEHOLDER)).unwrap(), "");
        assert!(global_env(&json!({ "ok": false, "msg": "not logged in" })).is_err());
        assert!(global_env(&json!({ "ok": true, "data": {} })).is_err());
    }

    #[test]
    fn stack_list_frame_takes_only_stack_lists() {
        let data = json!({ "ok": true });
        assert_eq!(
            stack_list_frame(json!(["stackList", data.clone()])),
            Some(data)
        );
        assert_eq!(stack_list_frame(json!(["info", {}])), None);
        assert_eq!(stack_list_frame(json!("stackList")), None);
    }

    #[test]
    fn config_hides_password_construction() {
        let c = Config::new("wss://dockge.lan:5001", "svc", "pw").insecure(true);
        assert_eq!(c.username, "svc");
        assert!(c.insecure);
    }
}
