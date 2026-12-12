# Nordkraft IO

An open-source container platform for small, sovereign clouds. One server binary, one CLI. Containers run in Kata micro-VMs, are reached through the user's own WireGuard tunnel, and are published to the internet only on request. Written in Rust. AGPL-3.0.

This repository is the whole platform: the controller/agent, the CLI with its MCP server, the energy meter daemon, the installer, the operator documentation and the user manual.

| Name | Meaning |
|---|---|
| **Nordkraft IO** | The platform in this repository. "Nordkraft" for short. |
| **Garage Cloud** | The public installation of it at [cloud.nordkraft.io](https://cloud.nordkraft.io): refurbished hardware in a garage in Ry, Denmark, early access by invitation. |
| **Nordkraft Cloud** | The company that runs Garage Cloud and offers dedicated installations. Its infrastructure configuration is not in this repository. |

Status: **Mark II**, in production at Garage Cloud since December 2026. Current release: see [releases](https://github.com/ft-karlsson/nordkraft-io-garage-cloud/releases). Manual (Danish): [docs.nordkraft.io](https://docs.nordkraft.io).

---

## Components

| Path | Binary / artifact | What it is |
|---|---|---|
| [`container-api/`](container-api) | `nordkraft-node` | The server. Runs as **controller** (API, scheduler, PostgreSQL, WireGuard identity, NATS), as **agent** (runs containers on a node, joins a controller over NATS), or as **hybrid** (both on one machine). |
| [`client-cli/`](client-cli) | `nordkraft` | The CLI. Talks to the controller over the user's WireGuard tunnel. Includes the MCP server (`nordkraft mcp`), the TUI, declarative `.nk` specs, backup/restore. |
| [`nordkraft-meterd/`](nordkraft-meterd) | `nordkraft-meterd` | Reads power meters (Bluetooth plug or PDU) once a minute and publishes watts per node on NATS. |
| [`scripts/`](scripts) | `install-node.sh`, `install.sh`, `uninstall.sh`, `smoke-dev.sh` | Node installer (Ubuntu 22.04/24.04, x86_64 or aarch64), CLI installer, end-to-end smoke test. |
| [`setup/`](setup) | Markdown + SQL | Operator documentation: self-hosting, WireGuard, pfSense ingress, custom domains, exposed ports, energy, monitoring, volume quotas, account lifecycle, peers. Schema and migrations. |
| [`docs/`](docs) | MkDocs site | The user manual, deployed to docs.nordkraft.io by CI. |
| [`examples/`](examples) | Mastra provider, `meters.toml` | A sandbox provider for [Mastra](https://mastra.ai) agents, and a meter configuration example. |
| [`tests/`](tests) | Snapshots | Output snapshots used by the smoke test. |

---

## Architecture

```
  user's laptop / CI / agent
        │  WireGuard (identity = public key)
        ▼
┌──────────────────────────┐
│ controller               │  nordkraft-node --mode controller|hybrid
│  • REST API :8001        │  bound to the WireGuard address only
│  • PostgreSQL            │  state, telemetry, energy, events
│  • NATS server :4222     │  controller ⇄ agents
│  • WireGuard peers       │  users, child peers, agents
│  • reconcilers           │  ingress, domains (ACME), expose, peers, deletion
└──────────┬───────────────┘
           │ NATS: assignments, heartbeats, telemetry, energy
     ┌─────┴───────────────┐        ┌─────────────────────┐
     │ agent node          │  ...   │ agent node          │
     │  • containerd       │        │  • containerd       │
     │  • Kata (KVM)       │        │  • Kata (KVM)       │
     │  • macvlan + nft    │        │  • macvlan + nft    │
     │  • internal API     │        │  • internal API     │
     └─────────────────────┘        └─────────────────────┘
           │
     ┌─────┴───────────────┐
     │ edge (pfSense)      │  HTTPS ingress, custom domains, exposed TCP ports
     └─────────────────────┘
```

**Identity.** The user's WireGuard public key is the credential. The controller maps the tunnel's source IP to the key to the account; there are no passwords or API tokens at runtime. The API is reachable only inside the tunnel. Users can add child peers (teammates, CI) with their own keys.

**Scheduling.** Agents send a heartbeat with disk and container state; the controller places new containers by the space a node actually has free and sends assignments over NATS. Hybrid mode runs workloads on the controller itself.

**Isolation.** The runtime is an explicit choice per node (`RUNTIME=kata|gvisor|runc`): a Kata Containers micro-VM on KVM, a gVisor user-space kernel where there is no KVM, or plain runc for development. A node that cannot provide its runtime refuses to start. Each container's own filesystem has an EROFS-backed cap (`ROOTFS_SNAPSHOTTER`, `NODE_ROOTFS_SIZE_MB`). Containers get an address on a macvlan network with per-tenant nftables rules; nothing is reachable from outside the tunnel until published.

**Publishing.** Three paths, all driven by reconcilers on the controller against a pfSense/HAProxy edge: HTTPS ingress on a platform subdomain with a wildcard certificate; the user's own domain with DNS verification and ACME (HTTP-01 served by the controller); and single TCP ports with an allowlist (or SNI routing). See [`setup/INGRESS_PFSENSE.md`](setup/INGRESS_PFSENSE.md), [`setup/CUSTOM_DOMAINS.md`](setup/CUSTOM_DOMAINS.md), [`setup/EXPOSE.md`](setup/EXPOSE.md).

**Exec and shell.** `shell`, `exec` and `wait` do not go over NATS: the controller connects to the agent's internal API (`/api/internal/…`, accepted only from `CONTROLLER_INTERNAL_IP`) and relays the stream to the CLI. Sandboxes are ordinary containers with lifecycle fields in their spec (`auto_stop`, `auto_delete`, labels).

**Telemetry.** Every agent publishes per-container CPU, memory, process count and network bytes once a minute plus a state snapshot in the heartbeat. The controller keeps minute rows for a week and hourly rows forever, decides alarms (node silent, crash-loop, disk full, container down) and pushes them through ntfy. See [`setup/MONITORING.md`](setup/MONITORING.md).

**Energy.** `nordkraft-meterd` publishes measured watts per node; agents publish CPU time per container; the controller attributes watts to containers, prices each minute with Energinet's grid CO₂ intensity for the node's price area, and rolls up hourly. See [`setup/ENERGY.md`](setup/ENERGY.md).

---

## What the platform does

| Area | CLI | Notes |
|---|---|---|
| Deploy and lifecycle | `deploy`, `list`, `logs`, `stop`, `start`, `restart`, `rm`, `wait`, `status`, `nodes --mine` | Images from public registries or the private registry; lifecycle fields (`auto_stop`, `auto_delete`) and labels in the spec |
| Declarative specs | `init`, `specs`, `diff`, `upgrade`, `edit`, `spec-set`, `spec-unset` | A `.nk` TOML file per container in `~/.nordkraft/deployments/`, with revision tracking |
| Private registry | `registry init`, `push`, `registry list` | Per-user registry reachable through the tunnel; `registry://` images in deploys |
| Volumes | `backup`, `restore` | One `tar.zst` on the user's machine; LVM snapshot when the node has it; XFS project quotas enforce `volume_size` |
| Shell and exec | `shell`, `exec`, `wait` | PTY shell, one-shot exec with exit code, stdin, timeout |
| Publishing | `ingress enable|disable|status`, `domain add|verify|status|remove`, `expose add|ls|allow|rm`, `ipv6 open|close` | HTTPS subdomain, own domain with automatic TLS, single TCP port with allowlist or SNI, IPv6 firewall |
| Access for others | `peer add|list|allow|revoke|rotate|rm` | Extra WireGuard peers scoped to the user's containers |
| Observability | `energy`, `status`, `nodes --mine`, `logs`, events | Watts and CO₂ per container, node hardware, alarms to the operator |
| Agents | `mcp install`, `mcp doctor`, `mcp` | MCP server over stdio for Claude Code, Claude Desktop and Cursor; same functions as the CLI, same tunnel |
| Account | `setup`, `auth login|status`, `account status|delete|restore` | Invite-token onboarding; deletion with grace period and automatic purge |

Full reference: [CLI](docs/reference/cli.md), [API](docs/reference/api.md).

---

## Self-hosting

Requirements: Ubuntu 22.04 or 24.04, x86_64 or aarch64. Kata needs KVM (VT-x/AMD-V, not available inside most VMs). A Raspberry Pi 4 is enough for a controller.

### Dev node (no WireGuard, no Kata, bridge networking)

```bash
git clone https://github.com/ft-karlsson/nordkraft-io-garage-cloud
cd nordkraft-io-garage-cloud
sudo bash scripts/install-node.sh --dev            # downloads the latest release
# or build from this checkout:
sudo bash scripts/install-node.sh --dev --build-from "$PWD"

nordkraft config set-api http://127.0.0.1:8001
nordkraft deploy nginx:alpine -p 80
nordkraft list
```

Dev mode has no authentication; keep it on localhost or a private network. On macOS, run the node in an OrbStack VM (see [`setup/SELF_HOSTING.md`](setup/SELF_HOSTING.md#on-a-mac-orbstack)).

### Hybrid (production, one machine)

```bash
sudo bash scripts/install-node.sh --kata           # --mode hybrid is the default
```

Installs containerd, nerdctl, CNI, PostgreSQL, WireGuard, NATS and Kata, writes `/etc/nordkraft/config.env` and the `nordkraft-node` systemd unit. The API binds to the WireGuard address (`172.20.0.254:8001`). Create the first user and invite as in [`setup/SETUP.md`](setup/SETUP.md) and [`setup/SETUP_WIREGUARD.md`](setup/SETUP_WIREGUARD.md), then run `nordkraft setup` with the invite token on a client.

### Agent (add a worker)

```bash
sudo bash scripts/install-node.sh --mode agent --controller 172.20.0.254 --kata
```

The script prints the agent's WireGuard public key. Add it as a peer on the controller, register the node in the `nodes` table, and the agent joins over NATS. The agent must accept TCP 8001 from the controller for shell/exec.

### Installer options

```
--mode hybrid|controller|agent   default hybrid
--dev                   dev preset (implies hybrid)
--controller <ip>       agent only
--runtime kata|gvisor|runc   what isolates containers (default runc); --kata = --runtime kata
--network macvlan|routed   (agent) macvlan on your own LAN, routed on cloud servers (default macvlan)
--egress <ip>           (agent) egress server: sandboxes' only way out, and the node's resolver
--binary <path>         use a local build instead of a GitHub release
--build-from <repo>     build container-api from a checkout
--version <tag>         pin a release
--bind <addr>           dev bind address
--force                 rewrite config.env and WireGuard config
--no-systemd            write configs only (containers, CI)
--reset                 (dev) wipe the dev database and all managed containers
```

The script is idempotent. The server applies the database schema itself on first start.

### Edge, domains, exposed ports, energy, monitoring

These are optional and documented per feature in [`setup/`](setup): a pfSense/HAProxy edge for ingress and exposed ports ([`INGRESS_PFSENSE.md`](setup/INGRESS_PFSENSE.md), [`EXPOSE.md`](setup/EXPOSE.md)), custom domains with ACME ([`CUSTOM_DOMAINS.md`](setup/CUSTOM_DOMAINS.md)), power meters ([`ENERGY.md`](setup/ENERGY.md), [`examples/meters.toml`](examples/meters.toml)), monitoring and alarms ([`MONITORING.md`](setup/MONITORING.md)), volume quotas ([`VOLUME_QUOTAS.md`](setup/VOLUME_QUOTAS.md)), account lifecycle ([`ACCOUNT_LIFECYCLE.md`](setup/ACCOUNT_LIFECYCLE.md)), child peers ([`CHILD_PEERS.md`](setup/CHILD_PEERS.md)).

---

## Configuration

`nordkraft-node` reads `/etc/nordkraft/config.env` (written by the installer; every value is an environment variable, see [`container-api/src/config.rs`](container-api/src/config.rs)). The ones that decide what a node is:

| Variable | Meaning |
|---|---|
| `NORDKRAFT_MODE` | `hybrid`, `controller` or `agent` |
| `NODE_ID`, `HOSTNAME` | This node's identity |
| `DATABASE_URL` | PostgreSQL (controller/hybrid) |
| `NATS_URL`, `NATS_ENABLED` | Messaging |
| `WG_INTERFACE`, `VPN_NETWORK`, `LOCAL_NETWORK` | WireGuard identity and the user network |
| `BIND_ADDRESS`, `BIND_PORT` | API bind; agents listen on their LAN/WireGuard address for the internal API |
| `CONTROLLER_URL`, `CONTROLLER_INTERNAL_IP` | Where an agent finds its controller, and who may call its internal API |
| `CONTAINERD_SOCKET`, `CONTAINER_RUNTIME`, `RUNTIME`, `KATA_RUNTIME_CLASS`, `RUNSC_PATH` | Runtime |
| `NETWORK_MODE`, `CONTAINER_NETWORK`, `AGENT_INTERFACE`, `EGRESS_ADDRESS` | `macvlan` (your own LAN), `routed` (cloud servers: a link and a /32 route per sandbox, the worker filters) or `bridge` (dev) |
| `ROOTFS_SNAPSHOTTER`, `NODE_ROOTFS_SIZE_MB`, `VOLUME_QUOTA`, `QUOTA_ENFORCED` | Rootfs cap and volume quotas |
| `ENERGY_ENABLED`, `ENERGY_PRICE_AREA`, `ENERGINET_API_URL` | Energy attribution |
| `MONITORING_ENABLED`, `MONITORING_ALERTS` | Telemetry and alarms |
| `ADMIN_API_KEY`, `ADMIN_ALLOWED_IPS`, `SIGNUP_API_URL` | Admin routes and the signup backend |
| `ACCOUNT_DELETION_GRACE_DAYS`, `ACCOUNT_DELETION_AUTO_PURGE` | Account lifecycle |
| `DEV_MODE` | Dev preset |

The CLI keeps its state in `~/.nordkraft/` (`connection.json` from `nordkraft setup`, `api_url` from `nordkraft config set-api`, `deployments/*.nk`).

---

## Building

Rust toolchain per [`rust-toolchain.toml`](rust-toolchain.toml). The server needs Linux (containerd); the CLI builds on Linux and macOS.

```bash
# CLI
cd client-cli && cargo build --release        # target/release/nordkraft

# Server
cd container-api && cargo build --release     # target/release/container-api (installed as nordkraft-node)

# Server from source without the installer (dev)
createuser nordkraft -P && createdb -O nordkraft nordkraft
cd container-api && cargo run -- --dev

# Meter daemon
cd nordkraft-meterd && cargo build --release
```

The MCP server is part of the CLI binary (`nordkraft mcp`), split into `core` (functions) and `cli` (presentation) under [`client-cli/src/`](client-cli/src).

---

## Testing and CI

- [`scripts/smoke-dev.sh`](scripts/smoke-dev.sh): end-to-end against a dev node (deploy, published ports, port allocation, logs, stop/start, `rm --force`, reset, exec), with output snapshots in [`tests/snapshots`](tests/snapshots).
- **E2E dev node** workflow: on every PR and push to `main`, installs a dev node on a clean Ubuntu runner with the installer, builds the CLI and runs the smoke test. Also lint: clippy, fmt, shellcheck.
- **Release** workflows: a pushed tag `vX.Y.Z` builds and publishes the CLI and the server for x86_64 and aarch64 as GitHub releases. `install.sh` and `install-node.sh` fetch the latest release; `nordkraft update` upgrades an installed CLI. **Branch build** produces artifacts without a release.
- **Docs** workflow: deploys [`docs/`](docs) to GitHub Pages on changes to `main`.

---

## Security

- Identity is the WireGuard public key; the API has no public surface and no runtime tokens.
- Each container runs in its own kernel (Kata on KVM). Tenants are separated by macvlan and per-tenant nftables rules.
- An exposed port is open only to its allowlist; `--public` must be confirmed explicitly.
- All SQL is parameterized (sqlx). Admin routes need `ADMIN_API_KEY` and an allowed source IP.
- Volumes are size-capped by XFS project quotas; rootfs is capped by the EROFS block size.
- The controller watches nodes, containers and the edge firewall and notifies the owner of the installation through ntfy.

Self-hosting is at your own risk. Read [`setup/SELF_HOSTING.md`](setup/SELF_HOSTING.md) and take the measures your situation needs. Dev mode has no authentication at all.

---

## Using the hosted installation

```bash
curl -fsSL https://cloud.nordkraft.io/install.sh | sh -s NKINVITE-your-token
nordkraft deploy nginx:alpine --name my-app -p 80
nordkraft ingress enable my-app --subdomain my-app     # https://my-app.nordkraft.cloud
nordkraft mcp install
```

Early access to Garage Cloud is by invitation at [cloud.nordkraft.io](https://cloud.nordkraft.io). Dedicated installations, hosted in Denmark or on your own infrastructure: frederik@nordkraft.io.

---

## License and contributing

AGPL-3.0, see [`LICENSE`](LICENSE). You can use, modify and self-host freely; if you offer a modified version as a network service, those changes must be published under the same license.

Issues and pull requests are welcome. The e2e workflow runs on every PR. Questions: frederik@nordkraft.io.

Built in Ry, Denmark, on hardware that would otherwise have been scrapped.
