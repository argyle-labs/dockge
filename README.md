<p align="center">
  <img src="assets/icon-256.png" width="120" alt="dockge" />
</p>

# dockge

[Dockge](https://github.com/louislam/dockge) is a self-hosted manager for Docker Compose stacks with a clean web UI. Unlike the local-only `docker` plugin, **dockge exposes a network surface** — so orca reaches many dockge instances **over the network** and manages their credentials, the same way the `proxmox` plugin handles PVE endpoints.

A first-party [orca](https://github.com/argyle-labs/orca) plugin. Dockge speaks **no REST API** — it is **Socket.IO v4**, auth = username/password → a JWT returned in the login ack, authorized per-connection. This plugin wraps orca's generic Socket.IO transport; it owns only dockge's event vocabulary.

Everything here works **two ways, both supported and documented**:

- **With orca** — register your instances, then drive stacks through orca's generic surfaces.
- **Without orca (standalone)** — run dockge straight from the shipped [`compose.yml`](compose.yml).

---

## Run it without orca

### Docker Compose

```sh
docker compose up -d
```

See [`compose.yml`](compose.yml) for the image (`louislam/dockge`), ports (**5001**), and the two persistent paths — its app data (`/app/data`) and the managed-stack directory (`/opt/stacks`).

### Other runtimes

| target | how |
| --- | --- |
| Podman | `podman compose -f compose.yml up -d` |
| LXC / VM | run the same image via Docker/Podman on the guest |
| Unraid | *Docker → Add Container* with the image/ports/volumes from `compose.yml` |

Upstream install docs: <https://github.com/louislam/dockge>.

### Backup & restore

Back up the two volumes above — that is the whole service state (stop the container first for a clean copy). Restore by putting them back and starting it. The shipped `scripts/backup.sh` / `scripts/restore.sh` do exactly this.

---

## With orca

orca reaches dockge instances over the network. There are **two surfaces**, both generic — the plugin adds no bespoke stack verbs.

### 1. Register instances — the endpoint registry

`dockge.*` is the registry of dockge **instances** (each with a network address + login). The password is stored in the secrets domain.

| command | what it does |
| --- | --- |
| `dockge.create` | register a dockge instance (`base_url`, `username`, `password`) |
| `dockge.list` | list registered instances (secret excluded) |
| `dockge.detail` | show one instance (secret excluded) |
| `dockge.update` | edit an instance's address / credentials |
| `dockge.delete` | remove an instance |

```jsonc
// dockge.create — register an instance (password flows to the secrets domain)
{ "name": "baldur", "base_url": "wss://baldur.example:5001", "username": "admin", "password": "…", "enabled": true }
```

### 2. Manage stacks — the generic unit surface

Every compose **stack** on every registered instance is surfaced as a `stack` **unit**. Its manager is `dockge@<instance>`, so a call routes to the right instance over Socket.IO. Drive it through orca's five-verb `unit` surface — no dockge-specific tools:

| verb | action(s) | what it does |
| --- | --- | --- |
| `list` | — | every stack on every enabled instance |
| `detail` | — | one stack's compose YAML / env / status, plus `ownership`: what it leaves without orca labels |
| `update` | `start` | start the stack |
| `update` | `stop` | stop the stack |
| `update` | `restart` | restart the stack |
| `update` | `down` | tear the stack down |
| `update` | `update` | pull + redeploy the stack |
| `update` | `remove` | delete the stack in dockge |
| `delete` | — | plan the stack's removal (apply with `update` `remove`) |
| `create` | `deploy` | register + deploy a new stack (`deployStack`, add-only) |
| `upsert` | `set` | deploy the stack, adding it if absent else redeploying |

The `update` actions are dry runs by default: without `{"execute": true}` as
the payload they report what would run (`"dryRun": true`) and never connect
to dockge. Unknown payload fields are refused, so a misspelled opt-in fails
instead of silently dry-running. With `execute`, a rejection from dockge is
returned as an error. `update`, `delete` and `upsert` require an admin
caller and refuse a request that carries none, before reading the payload.
`delete` only plans, since its args carry no payload for the opt-in; apply
it with `update` action `remove` and `{"execute": true}`. `create` cannot
check the caller itself (orca's `CreateArgs` carries none) and relies on the
surface's admin gate; it is a dry run unless the payload sets `execute`.

`create` and `upsert` merge orca's ownership labels (`orca.managed`,
`orca.owner=dockge`, `orca.stack`, `orca.service`, `orca.unit`, `orca.mount`)
into the compose. Without `"execute": true` in the payload they change nothing
and return the compose that would be sent plus its diff. Volumes and networks
the stack already had without orca labels are not relabeled, since compose
would recreate them. On a new stack, anonymous volumes become named volumes
`<project>_<service>_<path-slug>`. Dockge runs `docker compose` in the
stack's directory without `-p`, so the project is `COMPOSE_PROJECT_NAME` from
the stack's env, else dockge's `global.env` (read with `getSettings`), else
the compose `name:`, else the normalized stack name. An interpolated or
non-normalized project name, or a `global.env` that cannot be read, leaves the
stack unlabeled. Every
response lists the resources left without labels in `unlabeled`, with the
reasons in `notes`. The `update` action redeploys the stored
compose unchanged; run `upsert` to label an existing stack.

### Topology

dockge also registers a `topology` collector: one claim per stack per enabled
instance, so the fleet inventory records **which dockge host runs which stack**
(`provider_instance` = the instance name). dockge's remote Socket.IO surface
exposes no container network details, so these claims carry no MACs — they make
the stack layer visible in topology, while MAC-based parent nesting comes from
the co-located `docker`/`proxmox` collector on the host.

### Follow-ups

Deploy/backup/restore of the **dockge app itself** lands as a `service` domain
backend, and each dockge instance as a `deploy_target` for stacks — both
surfaced through orca's generic `service.*` / `deploy.*`, still with no bespoke
verbs.

---

## Layout

- `src/lib.rs` — the Socket.IO [`Client`] (dockge's event vocabulary over orca's transport).
- `src/tools.rs` — the `dockge.*` endpoint registry (`endpoint_resource!`).
- `src/unit_provider.rs` — stacks-as-units on the five-verb surface.
- `src/registration.rs` — the `unit` + `topology` domain-backend descriptors + FFI dispatch.
- `src/topology.rs` — the topology collector (one claim per stack per endpoint).
- `compose.yml` — standalone deployment.
- `scripts/` — provisioning / backup / restore helpers (the standalone path).
- `assets/` — plugin icon.
