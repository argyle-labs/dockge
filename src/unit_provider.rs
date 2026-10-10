//! Dockge [`UnitProvider`] — compose **stacks** across every registered dockge
//! instance, surfaced as units on the generic five-verb + `action` surface.
//!
//! One dockge plugin serves many instances, so a stack's [`UnitId::manager`] is
//! `dockge@<endpoint>` — `invoke` parses the endpoint out of it and drives the
//! right instance over Socket.IO. Each stack is a `stack` kind unit. Verbs map:
//! - [`Verb::List`]   → every stack on every enabled endpoint
//! - [`Verb::Detail`] → one stack's compose YAML / env / status, plus what it
//!   leaves without orca's ownership labels
//! - [`Verb::Update`] → action `start` / `stop` / `restart` / `down` / `update`
//! - [`Verb::Delete`] → remove the stack
//! - [`Verb::Create`] → action `deploy`: `deployStack` a new stack (add-only)
//! - [`Verb::Upsert`] → action `set`: deploy add-if-absent, else update
//!
//! Deploys merge orca's ownership labels into the compose (see
//! [`crate::ownership`]) and are dry runs unless the payload sets `execute`.
//!
//! Enumeration is resilient: an unreachable or failing endpoint is skipped
//! (logged), never fatal to the whole list.
#![allow(clippy::disallowed_types)]

use plugin_toolkit::anyhow::{self, Result};
use plugin_toolkit::contract::BoxFuture;
use plugin_toolkit::contract::unit::{
    ActionDecl, CreateArgs, DeleteArgs, DetailArgs, ItemOutcome, ItemsOutcome, KindDeclaration,
    ListArgs, UnitDescriptor, UnitId, UnitProvider, UpdateArgs, UpsertArgs, Verb, VerbArgs,
    VerbDecl, VerbOutcome,
};
use plugin_toolkit::schemars::{JsonSchema, schema_for};
use plugin_toolkit::serde::{Deserialize, Serialize};
use plugin_toolkit::serde_json::{self, Value, json};

use crate::Session;
use crate::ownership::{EnvFiles, Labeled, Previous};
use crate::tools::{enabled_endpoints, make_client};

const KIND: &str = "stack";

/// Typed payload for `Create { action: "deploy" }` and `Upsert { action: "set" }`
/// — everything dockge's `deployStack` (`docker compose up -d`) needs. `create`
/// always adds a fresh stack; `upsert` decides add-vs-update from whether the
/// named stack already exists on the endpoint.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(crate = "plugin_toolkit::serde")]
#[schemars(crate = "plugin_toolkit::schemars")]
pub struct StackDeployPayload {
    /// Registered dockge endpoint (instance name) to deploy on.
    pub endpoint: String,
    /// Stack name — the compose project directory dockge creates.
    pub name: String,
    /// The `docker-compose.yaml` document.
    pub compose_yaml: String,
    /// Optional `.env` contents for the stack (default: empty).
    #[serde(default)]
    pub compose_env: String,
    /// Deploy. Omitted, returns the compose that would be sent and its diff
    /// against `compose_yaml`, and changes nothing.
    #[serde(default)]
    pub execute: bool,
}

/// Payload for the lifecycle actions on `Verb::Update`.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(crate = "plugin_toolkit::serde", deny_unknown_fields)]
#[schemars(crate = "plugin_toolkit::schemars")]
pub struct StackActionPayload {
    /// Run the action. Omitted, says what would run and changes nothing.
    #[serde(default)]
    pub execute: bool,
}

/// Lifecycle actions accepted on `Verb::Update` — each maps to dockge's
/// single-arg `<op>Stack` event.
const ACTIONS: &[&str] = &["start", "stop", "restart", "down", "update", ACTION_REMOVE];

/// Deletes the stack in dockge: the executable form of `delete`, whose args
/// carry no payload for an opt-in.
const ACTION_REMOVE: &str = "remove";

/// Admin, failing closed: a request with no verified caller is refused.
fn require_caller_admin(
    subject: &str,
    caller: Option<&plugin_toolkit::contract::CallerIdentity>,
) -> Result<()> {
    match caller {
        Some(c) if c.role == "admin" => Ok(()),
        Some(c) => Err(anyhow::anyhow!(
            "{subject} requires role 'admin'; caller '{}' has '{}'",
            c.username,
            c.role
        )),
        None => Err(anyhow::anyhow!(
            "{subject} refused: the call carries no caller identity, so admin cannot be verified"
        )),
    }
}

/// The requests a deploy or detail makes, all on one dockge [`Session`].
pub(crate) trait Stacks {
    async fn list_stacks(&self) -> Result<Value>;
    async fn get_stack(&self, name: &str) -> Result<Value>;
    async fn global_env(&self) -> Result<String>;
    async fn deploy_stack(
        &self,
        name: &str,
        compose_yaml: &str,
        compose_env: &str,
        is_add: bool,
    ) -> Result<Value>;
}

impl Stacks for Session {
    async fn list_stacks(&self) -> Result<Value> {
        Session::list_stacks(self).await
    }

    async fn get_stack(&self, name: &str) -> Result<Value> {
        Session::get_stack(self, name).await
    }

    async fn global_env(&self) -> Result<String> {
        Session::global_env(self).await
    }

    async fn deploy_stack(
        &self,
        name: &str,
        compose_yaml: &str,
        compose_env: &str,
        is_add: bool,
    ) -> Result<Value> {
        Session::deploy_stack(self, name, compose_yaml, compose_env, is_add).await
    }
}

#[derive(Default)]
pub struct DockgeUnitProvider;

impl DockgeUnitProvider {
    pub fn new() -> Self {
        Self
    }

    fn manager(endpoint: &str) -> String {
        format!("dockge@{endpoint}")
    }

    fn endpoint_of(manager: &str) -> &str {
        manager.strip_prefix("dockge@").unwrap_or(manager)
    }

    fn unit_id(endpoint: &str, stack: &str) -> UnitId {
        UnitId {
            manager: Self::manager(endpoint),
            kind: KIND.into(),
            id: stack.to_string(),
            name: stack.to_string(),
        }
    }

    /// Collect `(endpoint, stack_name, stack_meta)` across every enabled
    /// endpoint, skipping any instance that can't be reached or listed.
    async fn all_stacks() -> Result<Vec<(String, String, Value)>> {
        let mut out = Vec::new();
        for ep in enabled_endpoints()? {
            let client = match make_client(&ep) {
                Ok(c) => c,
                Err(e) => {
                    plugin_toolkit::tracing::warn!("dockge endpoint {ep}: {e}");
                    continue;
                }
            };
            let listed = match client.connect().await {
                Ok(session) => {
                    let list = session.list_stacks().await;
                    session.close().await;
                    list
                }
                Err(e) => Err(e),
            };
            match listed {
                Ok(list) => {
                    if let Some(obj) = list.as_object() {
                        for (name, meta) in obj {
                            out.push((ep.clone(), name.clone(), meta.clone()));
                        }
                    }
                }
                Err(e) => {
                    plugin_toolkit::tracing::warn!("dockge endpoint {ep} list_stacks: {e}");
                }
            }
        }
        Ok(out)
    }

    async fn do_list(&self, _args: ListArgs) -> Result<VerbOutcome> {
        let stacks = Self::all_stacks().await?;
        let items = stacks
            .into_iter()
            .map(|(ep, name, meta)| {
                ItemOutcome::new(
                    Self::unit_id(&ep, &name),
                    serde_json::to_string(&json!({
                        "endpoint": ep,
                        "stack": name,
                        "meta": meta,
                    }))
                    .unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>();
        let total = items.len() as u64;
        Ok(VerbOutcome::Items(ItemsOutcome {
            items,
            total: Some(total),
        }))
    }

    async fn do_detail(&self, args: DetailArgs) -> Result<VerbOutcome> {
        let ep = Self::endpoint_of(&args.id.manager).to_string();
        let session = make_client(&ep)?.connect().await?;
        let out = Self::detail(&session, args).await;
        session.close().await;
        out
    }

    async fn detail(s: &impl Stacks, args: DetailArgs) -> Result<VerbOutcome> {
        let mut stack = s.get_stack(&args.id.id).await?;
        let global = s.global_env().await.map_err(|e| format!("{e:#}"));
        let env = EnvFiles {
            global: global.as_deref().map_err(String::as_str),
            stack: stack
                .pointer("/stack/composeENV")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        };
        let ownership = match stack.pointer("/stack/composeYAML").and_then(Value::as_str) {
            Some(yaml) => match crate::ownership::audit(yaml, &args.id.id, env) {
                Ok(c) => json!({ "complete": c.is_complete(), "unlabeled": c }),
                Err(e) => json!({ "error": format!("{e:#}") }),
            },
            None => json!({ "error": "dockge returned no compose for this stack" }),
        };
        if let Some(obj) = stack.as_object_mut() {
            obj.insert("ownership".into(), ownership);
        }
        Ok(VerbOutcome::Item(ItemOutcome::new(
            args.id,
            serde_json::to_string(&stack).unwrap_or_default(),
        )))
    }

    /// The action payload; absent or empty means a dry run.
    fn parse_action_payload(raw: Option<&str>) -> Result<StackActionPayload> {
        match raw.map(str::trim) {
            None | Some("") => Ok(StackActionPayload::default()),
            Some(raw) => {
                serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("action payload: {e}"))
            }
        }
    }

    async fn do_update(&self, args: UpdateArgs) -> Result<VerbOutcome> {
        Self::update(args, |ep, stack, op| async move {
            let session = make_client(&ep)?.connect().await?;
            let ack = if op == ACTION_REMOVE {
                session.delete_stack(&stack).await
            } else {
                session.stack_action(&stack, op).await
            };
            session.close().await;
            ack
        })
        .await
    }

    /// A lifecycle action; `act(endpoint, stack, op)` connects and runs it,
    /// and is only called with `execute`.
    async fn update<F, Fut>(args: UpdateArgs, act: F) -> Result<VerbOutcome>
    where
        F: FnOnce(String, String, &'static str) -> Fut,
        Fut: std::future::Future<Output = Result<Value>>,
    {
        require_caller_admin("dockge stack update", args.caller.as_ref())?;
        let ep = Self::endpoint_of(&args.id.manager).to_string();
        let Some(op) = ACTIONS.iter().copied().find(|a| *a == args.action) else {
            return Err(anyhow::anyhow!(
                "unknown stack update action: {}",
                args.action
            ));
        };
        let payload = Self::parse_action_payload(args.payload.as_deref())?;
        let stack = args.id.id.clone();
        let body = if payload.execute {
            let ack = act(ep.clone(), stack.clone(), op).await?;
            if !crate::ack_ok(&ack) {
                return Err(anyhow::anyhow!(
                    "dockge rejected {op} of {stack} on {ep}: {}",
                    crate::ack_msg(&ack)
                ));
            }
            json!({
                "endpoint": ep,
                "stack": stack,
                "action": op,
                "dryRun": false,
                "changed": true,
                "message": format!("{op} {stack} on {ep}"),
            })
        } else {
            json!({
                "endpoint": ep,
                "stack": stack,
                "action": op,
                "dryRun": true,
                "changed": false,
                "message": format!("would {op} {stack} on {ep}"),
                "howToExecute": "re-invoke with payload {\"execute\": true}",
            })
        };
        Ok(VerbOutcome::Item(ItemOutcome::new(
            args.id,
            serde_json::to_string(&body).unwrap_or_default(),
        )))
    }

    /// Never acts: delete's args carry no payload for the opt-in, so the plan
    /// names the `remove` update action that does.
    async fn do_delete(&self, args: DeleteArgs) -> Result<VerbOutcome> {
        Self::delete_plan(args)
    }

    fn delete_plan(args: DeleteArgs) -> Result<VerbOutcome> {
        require_caller_admin("dockge stack delete", args.caller.as_ref())?;
        let ep = Self::endpoint_of(&args.id.manager).to_string();
        let body = json!({
            "endpoint": ep,
            "stack": args.id.id,
            "dryRun": true,
            "changed": false,
            "message": format!("would delete {} on {ep}", args.id.id),
            "howToExecute": format!("update action={ACTION_REMOVE} with payload {{\"execute\": true}}"),
        });
        Ok(VerbOutcome::Item(ItemOutcome::new(
            args.id,
            serde_json::to_string(&body).unwrap_or_default(),
        )))
    }

    /// Parse the shared deploy payload from a create/upsert args string.
    fn parse_deploy_payload(raw: Option<String>) -> Result<StackDeployPayload> {
        let raw = raw.ok_or_else(|| anyhow::anyhow!("deploy requires a payload"))?;
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("deploy payload: {e}"))
    }

    /// The compose actually sent to dockge for `p`: bind propagation forced
    /// and ownership labels merged in.
    fn prepare(
        p: &StackDeployPayload,
        previous: Previous<'_>,
        global: Result<&str, &str>,
    ) -> Result<Labeled> {
        // Force `rslave` propagation on bind mounts so a host CIFS/NFS remount
        // propagates INTO the container (orca #402 Part B). Never block a
        // deploy on this transform — fall back to the original YAML.
        let (compose_yaml, mut notes) =
            crate::compose_mounts::ensure_bind_propagation(&p.compose_yaml)
                .unwrap_or_else(|_| (p.compose_yaml.clone(), Vec::new()));
        let env = EnvFiles {
            global,
            stack: &p.compose_env,
        };
        let mut labeled = crate::ownership::label(&compose_yaml, &p.name, previous, env)?;
        notes.append(&mut labeled.notes);
        labeled.notes = notes;
        Ok(labeled)
    }

    /// `labeled.notes`, plus the engine state the labels on volumes and
    /// networks new to the stack assume: the plugin cannot see whether they
    /// exist.
    fn dry_run_notes(labeled: &Labeled) -> Vec<String> {
        let mut notes = labeled.notes.clone();
        notes.extend(labeled.assumed_new.iter().map(|r| {
            format!("{r} will be labeled, assuming it does not already exist in the engine")
        }));
        notes
    }

    /// Deploy a stack. `is_add` = true creates a fresh stack (dockge errors if it
    /// already exists); false updates an existing one. A dry run unless
    /// `p.execute`.
    async fn deploy(
        s: &impl Stacks,
        p: StackDeployPayload,
        is_add: bool,
        previous: Previous<'_>,
    ) -> Result<VerbOutcome> {
        let global = s.global_env().await.map_err(|e| format!("{e:#}"));
        let labeled = Self::prepare(&p, previous, global.as_deref().map_err(String::as_str))?;
        let body = if p.execute {
            let ack = s
                .deploy_stack(&p.name, &labeled.yaml, &p.compose_env, is_add)
                .await?;
            if !crate::ack_ok(&ack) {
                return Err(anyhow::anyhow!(
                    "dockge rejected deploy of {} on {}: {}",
                    p.name,
                    p.endpoint,
                    crate::ack_msg(&ack)
                ));
            }
            json!({
                "endpoint": p.endpoint,
                "stack": p.name,
                "dryRun": false,
                "deployed": true,
                "notes": labeled.notes,
                "unlabeled": labeled.unlabeled,
            })
        } else {
            json!({
                "endpoint": p.endpoint,
                "stack": p.name,
                "dryRun": true,
                "deployed": false,
                "add": is_add,
                "diff": crate::ownership::diff(&p.compose_yaml, &labeled.yaml),
                "composeYaml": labeled.yaml,
                "notes": Self::dry_run_notes(&labeled),
                "unlabeled": labeled.unlabeled,
            })
        };
        Ok(VerbOutcome::Item(ItemOutcome::new(
            Self::unit_id(&p.endpoint, &p.name),
            serde_json::to_string(&body).unwrap_or_default(),
        )))
    }

    /// Not admin-checked here: orca's `CreateArgs` carries no caller yet
    /// (orca#788), so the surface's admin gate is the only check. The deploy is
    /// a dry run unless the payload sets `execute`.
    async fn do_create(&self, args: CreateArgs) -> Result<VerbOutcome> {
        if args.action != "deploy" {
            return Err(anyhow::anyhow!(
                "unknown stack create action: {}",
                args.action
            ));
        }
        let p = Self::parse_deploy_payload(args.payload)?;
        let session = make_client(&p.endpoint)?.connect().await?;
        // Create is add-only: dockge rejects deploying over an existing stack.
        let out = Self::deploy(&session, p, true, Previous::New).await;
        session.close().await;
        out
    }

    /// Idempotent create-or-update: add the stack if absent on the endpoint,
    /// otherwise redeploy over the existing one.
    async fn do_upsert(&self, args: UpsertArgs) -> Result<VerbOutcome> {
        require_caller_admin("dockge stack upsert", args.caller.as_ref())?;
        let p = Self::parse_deploy_payload(args.payload)?;
        let session = make_client(&p.endpoint)?.connect().await?;
        let out = Self::upsert(&session, p).await;
        session.close().await;
        out
    }

    async fn upsert(s: &impl Stacks, p: StackDeployPayload) -> Result<VerbOutcome> {
        let exists = s
            .list_stacks()
            .await?
            .as_object()
            .is_some_and(|o| o.contains_key(&p.name));
        if !exists {
            return Self::deploy(s, p, true, Previous::New).await;
        }
        let current = s.get_stack(&p.name).await.ok();
        let field = |k: &str| {
            current
                .as_ref()
                .and_then(|s| s.pointer(&format!("/stack/{k}")))
                .and_then(Value::as_str)
        };
        let previous = match field("composeYAML") {
            Some(yaml) => Previous::Compose {
                yaml,
                env: field("composeENV").unwrap_or_default(),
            },
            None => Previous::Unknown,
        };
        Self::deploy(s, p, false, previous).await
    }
}

impl UnitProvider for DockgeUnitProvider {
    fn name(&self) -> &str {
        "dockge"
    }

    fn declarations(&self) -> Vec<KindDeclaration> {
        vec![KindDeclaration {
            kind: KIND.into(),
            verbs: vec![
                VerbDecl::list(),
                VerbDecl::detail(),
                VerbDecl {
                    verb: Verb::Update,
                    query_schema: None,
                    actions: ACTIONS
                        .iter()
                        .map(|a| ActionDecl {
                            action: (*a).into(),
                            payload_schema: Some(schema_for!(StackActionPayload)),
                            response_schema: None,
                        })
                        .collect(),
                },
                VerbDecl {
                    verb: Verb::Delete,
                    query_schema: None,
                    actions: vec![],
                },
                VerbDecl {
                    verb: Verb::Create,
                    query_schema: None,
                    actions: vec![ActionDecl {
                        action: "deploy".into(),
                        payload_schema: Some(schema_for!(StackDeployPayload)),
                        response_schema: None,
                    }],
                },
                VerbDecl {
                    verb: Verb::Upsert,
                    query_schema: None,
                    actions: vec![ActionDecl {
                        action: "set".into(),
                        payload_schema: Some(schema_for!(StackDeployPayload)),
                        response_schema: None,
                    }],
                },
            ],
            // Dockge manages compose stacks it deploys itself; it declares no
            // restore-sufficient state to core's backup layer.
            backup_spec: None,
        }]
    }

    fn units(&self) -> BoxFuture<'_, Result<Vec<UnitDescriptor>>> {
        Box::pin(async move {
            let stacks = Self::all_stacks().await?;
            Ok(stacks
                .into_iter()
                .map(|(ep, name, _)| UnitDescriptor {
                    id: Self::unit_id(&ep, &name),
                    verbs: vec![Verb::List, Verb::Detail, Verb::Update, Verb::Delete],
                    parent: None,
                })
                .collect())
        })
    }

    fn invoke(&self, args: VerbArgs) -> BoxFuture<'_, Result<VerbOutcome>> {
        Box::pin(async move {
            match args {
                VerbArgs::List(a) => self.do_list(a).await,
                VerbArgs::Detail(a) => self.do_detail(a).await,
                VerbArgs::Update(a) => self.do_update(a).await,
                VerbArgs::Delete(a) => self.do_delete(a).await,
                VerbArgs::Create(a) => self.do_create(a).await,
                VerbArgs::Upsert(a) => self.do_upsert(a).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_round_trips_endpoint() {
        let id = DockgeUnitProvider::unit_id("baldur", "sonarr");
        assert_eq!(id.manager, "dockge@baldur");
        assert_eq!(DockgeUnitProvider::endpoint_of(&id.manager), "baldur");
        assert_eq!(id.id, "sonarr");
        assert_eq!(id.kind, "stack");
    }

    #[test]
    fn endpoint_of_tolerates_bare_manager() {
        assert_eq!(DockgeUnitProvider::endpoint_of("freyr"), "freyr");
    }

    fn payload(yaml: &str) -> StackDeployPayload {
        DockgeUnitProvider::parse_deploy_payload(Some(
            json!({ "endpoint": "baldur", "name": "media", "compose_yaml": yaml }).to_string(),
        ))
        .unwrap()
    }

    #[test]
    fn deploy_payload_defaults_to_dry_run() {
        assert!(!payload("services: {}\n").execute);
    }

    #[test]
    fn prepare_labels_and_forces_bind_propagation() {
        let p =
            payload("services:\n  app:\n    image: x\n    volumes:\n      - /srv/media:/data\n");
        let l = DockgeUnitProvider::prepare(&p, Previous::New, Ok("")).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&l.yaml).unwrap();
        let app = &v["services"]["app"];
        assert_eq!(app["volumes"][0]["bind"]["propagation"], "rslave");
        assert_eq!(app["labels"][crate::labels::OWNER], "dockge");
        assert_eq!(app["labels"][crate::labels::UNIT], "media");
        let d = crate::ownership::diff(&p.compose_yaml, &l.yaml);
        assert!(d.contains("+    labels:"), "{d}");
    }

    #[test]
    fn new_stack_dry_run_names_what_it_assumes_is_absent() {
        let p = payload(
            "services:\n  app:\n    image: x\n    volumes:\n      - data:/data\nvolumes:\n  data:\n",
        );
        let l = DockgeUnitProvider::prepare(&p, Previous::New, Ok("")).unwrap();
        let notes = DockgeUnitProvider::dry_run_notes(&l);
        for r in ["volume 'data'", "network 'default'"] {
            assert!(
                notes.contains(&format!(
                    "{r} will be labeled, assuming it does not already exist in the engine"
                )),
                "{notes:?}"
            );
        }
        let l = DockgeUnitProvider::prepare(
            &p,
            Previous::Compose {
                yaml: &p.compose_yaml,
                env: "",
            },
            Ok(""),
        )
        .unwrap();
        assert!(l.assumed_new.is_empty(), "{:?}", l.assumed_new);
    }

    #[test]
    fn prepare_takes_the_project_from_compose_env() {
        let mut p = payload("name: other\nservices:\n  app:\n    image: x\n");
        p.compose_env = "TZ=UTC\nCOMPOSE_PROJECT_NAME=tv\n".into();
        let l = DockgeUnitProvider::prepare(&p, Previous::New, Ok("")).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&l.yaml).unwrap();
        assert_eq!(v["services"]["app"]["labels"][crate::labels::STACK], "tv");
    }

    #[test]
    fn stack_env_beats_global_env_and_an_unread_global_env_labels_nothing() {
        let mut p = payload("services:\n  app:\n    image: x\n");
        let stack_of = |l: &Labeled| -> serde_yaml::Value {
            let v: serde_yaml::Value = serde_yaml::from_str(&l.yaml).unwrap();
            v["services"]["app"]["labels"][crate::labels::STACK].clone()
        };
        let global = Ok("COMPOSE_PROJECT_NAME=films\n");
        let l = DockgeUnitProvider::prepare(&p, Previous::New, global).unwrap();
        assert_eq!(stack_of(&l), "films");
        p.compose_env = "COMPOSE_PROJECT_NAME=tv\n".into();
        let l = DockgeUnitProvider::prepare(&p, Previous::New, global).unwrap();
        assert_eq!(stack_of(&l), "tv");

        p.compose_env.clear();
        let l = DockgeUnitProvider::prepare(&p, Previous::New, Err("timed out")).unwrap();
        assert_eq!(l.yaml, p.compose_yaml);
        assert_eq!(l.unlabeled, ["service 'app'", "network 'default'"]);
        assert!(
            l.notes
                .iter()
                .any(|n| n.contains("global.env could not be read") && n.contains("timed out")),
            "{:?}",
            l.notes
        );
    }

    /// Records every request so a test can see what one verb sent over its
    /// one session.
    #[derive(Default)]
    struct Recorder {
        stacks: Value,
        stack: Value,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl Recorder {
        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Stacks for Recorder {
        async fn list_stacks(&self) -> Result<Value> {
            self.log("list".into());
            Ok(self.stacks.clone())
        }

        async fn get_stack(&self, name: &str) -> Result<Value> {
            self.log(format!("get {name}"));
            Ok(self.stack.clone())
        }

        async fn global_env(&self) -> Result<String> {
            self.log("getSettings".into());
            Ok(String::new())
        }

        async fn deploy_stack(
            &self,
            name: &str,
            _compose_yaml: &str,
            _compose_env: &str,
            is_add: bool,
        ) -> Result<Value> {
            self.log(format!("deploy {name} add={is_add}"));
            Ok(json!({ "ok": true }))
        }
    }

    const COMPOSE: &str = "services:\n  app:\n    image: x\n";

    #[tokio::test]
    async fn upsert_of_an_existing_stack_runs_on_one_session() {
        let s = Recorder {
            stacks: json!({ "media": {} }),
            stack: json!({ "stack": { "composeYAML": COMPOSE, "composeENV": "" } }),
            ..Recorder::default()
        };
        let mut p = payload(COMPOSE);
        p.execute = true;
        DockgeUnitProvider::upsert(&s, p).await.unwrap();
        assert_eq!(
            s.calls(),
            ["list", "get media", "getSettings", "deploy media add=false"]
        );
    }

    #[tokio::test]
    async fn upsert_of_a_new_stack_adds_it_on_one_session() {
        let s = Recorder {
            stacks: json!({}),
            ..Recorder::default()
        };
        let mut p = payload(COMPOSE);
        p.execute = true;
        DockgeUnitProvider::upsert(&s, p).await.unwrap();
        assert_eq!(s.calls(), ["list", "getSettings", "deploy media add=true"]);
    }

    #[tokio::test]
    async fn a_dry_run_deploy_never_sends_the_compose() {
        let s = Recorder::default();
        DockgeUnitProvider::deploy(&s, payload(COMPOSE), true, Previous::New)
            .await
            .unwrap();
        assert_eq!(s.calls(), ["getSettings"]);
    }

    #[tokio::test]
    async fn detail_reads_the_stack_and_settings_on_one_session() {
        let s = Recorder {
            stack: json!({ "stack": { "composeYAML": COMPOSE, "composeENV": "" } }),
            ..Recorder::default()
        };
        let args = DetailArgs {
            id: DockgeUnitProvider::unit_id("baldur", "media"),
            query: Default::default(),
        };
        let VerbOutcome::Item(item) = DockgeUnitProvider::detail(&s, args).await.unwrap() else {
            panic!("detail returns an item");
        };
        assert_eq!(s.calls(), ["get media", "getSettings"]);
        assert!(item.payload.contains("\"ownership\""), "{}", item.payload);
    }

    #[test]
    fn declarations_cover_lifecycle_actions() {
        let decls = DockgeUnitProvider::new().declarations();
        let stack = decls.iter().find(|d| d.kind == "stack").unwrap();
        let update = stack.verbs.iter().find(|v| v.verb == Verb::Update).unwrap();
        for want in ACTIONS {
            assert!(
                update.actions.iter().any(|a| a.action == *want),
                "missing action {want}"
            );
        }
    }

    #[test]
    fn lifecycle_actions_default_to_a_dry_run() {
        for raw in [None, Some(""), Some("{}"), Some("{\"execute\": false}")] {
            assert!(
                !DockgeUnitProvider::parse_action_payload(raw)
                    .unwrap()
                    .execute,
                "{raw:?}"
            );
        }
        assert!(
            DockgeUnitProvider::parse_action_payload(Some("{\"execute\": true}"))
                .unwrap()
                .execute
        );
        assert!(DockgeUnitProvider::parse_action_payload(Some("nope")).is_err());
        assert!(
            DockgeUnitProvider::parse_action_payload(Some("{\"exectue\": true}")).is_err(),
            "a misspelled opt-in is refused, not read as a dry run"
        );
    }

    fn caller(role: &str) -> plugin_toolkit::contract::CallerIdentity {
        plugin_toolkit::contract::CallerIdentity {
            user_id: "u".into(),
            username: "op".into(),
            role: role.into(),
            can_mutate: true,
        }
    }

    fn update_args(action: &str, payload: Option<&str>) -> UpdateArgs {
        let mut args: UpdateArgs = serde_json::from_value(json!({
            "id": DockgeUnitProvider::unit_id("baldur", "media"),
            "action": action,
            "payload": payload,
        }))
        .unwrap();
        args.caller = Some(caller("admin"));
        args
    }

    fn body(out: VerbOutcome) -> Value {
        let VerbOutcome::Item(item) = out else {
            panic!("update returns an item");
        };
        serde_json::from_str(&item.payload).unwrap()
    }

    #[tokio::test]
    async fn a_dry_run_update_never_connects() {
        let connected = std::cell::Cell::new(false);
        for payload in [None, Some("{}"), Some("{\"execute\": false}")] {
            let out = DockgeUnitProvider::update(update_args("down", payload), |_, _, _| {
                connected.set(true);
                async { Ok(json!({ "ok": true })) }
            })
            .await
            .unwrap();
            let b = body(out);
            assert_eq!(b["dryRun"], true);
            assert_eq!(b["changed"], false);
            assert_eq!(b["message"], "would down media on baldur");
        }
        assert!(!connected.get(), "no client without execute");
    }

    #[tokio::test]
    async fn an_executed_update_acts_once_and_checks_the_ack() {
        let calls = std::cell::RefCell::new(Vec::new());
        let out = DockgeUnitProvider::update(
            update_args("restart", Some("{\"execute\": true}")),
            |ep, stack, op| {
                calls.borrow_mut().push(format!("{op} {stack} on {ep}"));
                async { Ok(json!({ "ok": true })) }
            },
        )
        .await
        .unwrap();
        assert_eq!(body(out)["dryRun"], false);
        assert_eq!(*calls.borrow(), ["restart media on baldur"]);

        let err = DockgeUnitProvider::update(
            update_args("stop", Some("{\"execute\": true}")),
            |_, _, _| async { Ok(json!({ "ok": false, "msg": "busy" })) },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("rejected stop of media on baldur: busy"),
            "{err}"
        );
        assert!(
            DockgeUnitProvider::update(update_args("explode", None), |_, _, _| async {
                Ok(Value::Null)
            })
            .await
            .is_err()
        );
    }

    #[test]
    fn lifecycle_actions_declare_the_execute_payload() {
        let decls = DockgeUnitProvider::new().declarations();
        let update = decls[0]
            .verbs
            .iter()
            .find(|v| v.verb == Verb::Update)
            .unwrap();
        let schema = update.actions[0].payload_schema.as_ref().unwrap();
        assert!(
            schema.pointer("/properties/execute").is_some(),
            "{schema:?}"
        );
    }

    #[tokio::test]
    async fn update_refuses_a_missing_or_non_admin_caller_before_parsing() {
        let connected = std::cell::Cell::new(false);
        for who in [None, Some(caller("member")), Some(caller("user"))] {
            let mut args = update_args("down", Some("not json"));
            args.caller = who;
            let err = DockgeUnitProvider::update(args, |_, _, _| {
                connected.set(true);
                async { Ok(json!({ "ok": true })) }
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("no caller identity") || err.contains("requires role 'admin'"),
                "refused before the payload is read: {err}"
            );
        }
        assert!(!connected.get());
    }

    #[tokio::test]
    async fn remove_deletes_only_with_the_opt_in() {
        let calls = std::cell::RefCell::new(Vec::new());
        let plan = DockgeUnitProvider::update(update_args(ACTION_REMOVE, None), |_, _, op| {
            calls.borrow_mut().push(op);
            async { Ok(json!({ "ok": true })) }
        })
        .await
        .unwrap();
        assert_eq!(body(plan)["dryRun"], true);
        DockgeUnitProvider::update(
            update_args(ACTION_REMOVE, Some("{\"execute\": true}")),
            |_, _, op| {
                calls.borrow_mut().push(op);
                async { Ok(json!({ "ok": true })) }
            },
        )
        .await
        .unwrap();
        assert_eq!(*calls.borrow(), [ACTION_REMOVE]);
    }

    #[test]
    fn delete_only_plans_and_needs_an_admin_caller() {
        let args = |who| DeleteArgs {
            id: DockgeUnitProvider::unit_id("baldur", "media"),
            caller: who,
        };
        let b = body(DockgeUnitProvider::delete_plan(args(Some(caller("admin")))).unwrap());
        assert_eq!(b["dryRun"], true);
        assert!(
            b["howToExecute"]
                .as_str()
                .unwrap()
                .contains("action=remove")
        );
        for who in [None, Some(caller("user"))] {
            assert!(DockgeUnitProvider::delete_plan(args(who)).is_err());
        }
    }

    #[tokio::test]
    async fn upsert_needs_an_admin_caller() {
        for who in [None, Some(caller("member"))] {
            let mut args: UpsertArgs = serde_json::from_value(json!({
                "id": DockgeUnitProvider::unit_id("baldur", "media"),
                "action": "set",
                "payload": "{}",
            }))
            .unwrap();
            args.caller = who;
            let err = DockgeUnitProvider::new()
                .do_upsert(args)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("admin"), "{err}");
        }
    }
}
