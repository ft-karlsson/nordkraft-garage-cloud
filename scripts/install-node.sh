#!/bin/bash
set -euo pipefail

# =============================================================================
# Nordkraft node installer — Ubuntu 22.04 / 24.04, x86_64 or aarch64
#
# A Nordkraft node is one binary (nordkraft-node) run in one of three modes:
#   hybrid      controller + agent on the same machine (default, the single-box setup)
#   controller  API, scheduler, database — no workloads
#   agent       workloads only, joins a controller over NATS
#   egress      the installation's one way out (nordkraft-egressd): no containers, no API.
#               Sandboxes resolve through it and leave through it, and every connection is logged
#
#   sudo bash install-node.sh                         hybrid node
#   sudo bash install-node.sh --mode agent --controller 10.0.0.200
#   sudo bash install-node.sh --mode egress --listen 10.0.2.40 --sources 172.21.0.0/16,10.0.2.30
#   sudo bash install-node.sh --dev                   local dev: hybrid, no WireGuard, no NATS,
#                                                     bridge networking, API on 127.0.0.1:8001
#
# Options
#   --mode hybrid|controller|agent|egress   (default: hybrid)
#   --dev                   dev preset (implies --mode hybrid, skips WireGuard/NATS, runtime runc)
#   --controller <ip>       (agent only) controller's internal IP
#   --runtime kata|gvisor|runc   what isolates containers on this node (default: runc).
#                           kata: a micro-VM per container, needs KVM. gvisor: a user-space
#                           kernel per container, runs on ordinary cloud servers.
#                           --dev takes runc or gvisor
#   --kata                  same as --runtime kata
#   --binary <path>         use a locally built binary instead of downloading a release
#   --build-from <repo>     build container-api from a checkout on this machine (installs rustup + gcc)
#   --version <tag>         release tag to download (default: latest)
#   --network macvlan|routed   (agent only) how containers are networked (default: macvlan).
#                           macvlan: a LAN segment per user, for nodes on your own switch.
#                           routed: a link and a /32 route per sandbox, for cloud servers
#   --egress <ip>           (agent only) the installation's egress server: the only way out
#                           for sandboxes, and this node's own resolver
#   --bind <addr>           API bind address. --dev: default 127.0.0.1 (0.0.0.0 for LAN).
#                           agent: default 0.0.0.0; give the private address on a cloud server
#   --listen <ip>           (egress) this server's address on the private network
#   --sources <cidr,...>    (egress) who may use the way out: the sandbox range and the
#                           workers' own addresses
#   --public-iface <name>   (egress) interface outgoing connections leave through
#                           (default: the one the default route uses)
#   --sandbox-route-via <ip>   (egress) the worker that hosts the sandboxes; answers to
#                           172.21.0.0/16 go back through it
#   --no-systemd            write configs but do not manage services (containers, CI)
#   --reset                 (dev) wipe the dev database and all managed containers, then restart
#
# Idempotent: safe to re-run. Existing config.env is kept unless --force.
# =============================================================================

MODE="hybrid"
DEV=false
RUNTIME="runc"
NETWORK="macvlan"
EGRESS_IP=""
EGRESS_LISTEN=""
EGRESS_SOURCES=""
EGRESS_PUBLIC_IFACE=""
SANDBOX_ROUTE_VIA=""
FORCE=false
CONTROLLER_IP=""
LOCAL_BINARY=""
BUILD_FROM=""
NORDKRAFT_VERSION="${NORDKRAFT_VERSION:-latest}"
DEV_BIND=""
USE_SYSTEMD=true
RESET=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)        MODE="$2"; shift 2 ;;
    --role)        MODE="$2"; [[ "$MODE" == "server" ]] && MODE="hybrid"; shift 2 ;;  # legacy
    --dev)         DEV=true; shift ;;
    --runtime)     RUNTIME="$2"; shift 2 ;;
    --kata)        RUNTIME="kata"; shift ;;
    --network)     NETWORK="$2"; shift 2 ;;
    --egress)      EGRESS_IP="$2"; shift 2 ;;
    --listen)      EGRESS_LISTEN="$2"; shift 2 ;;
    --sources)     EGRESS_SOURCES="$2"; shift 2 ;;
    --public-iface) EGRESS_PUBLIC_IFACE="$2"; shift 2 ;;
    --sandbox-route-via) SANDBOX_ROUTE_VIA="$2"; shift 2 ;;
    --force)       FORCE=true; shift ;;
    --controller)  CONTROLLER_IP="$2"; shift 2 ;;
    --binary)      LOCAL_BINARY="$2"; shift 2 ;;
    --build-from)  BUILD_FROM="$2"; shift 2 ;;
    --version)     NORDKRAFT_VERSION="$2"; shift 2 ;;
    --bind)        DEV_BIND="$2"; shift 2 ;;
    --no-systemd)  USE_SYSTEMD=false; shift ;;
    --reset)       RESET=true; shift ;;
    -h|--help)     sed -n '4,49p' "$0"; exit 0 ;;
    *) echo "Unknown option: $1"; exit 1 ;;
  esac
done

case "$MODE" in hybrid|controller|agent|egress) ;; *) echo "--mode must be hybrid, controller, agent or egress"; exit 1 ;; esac
if [[ "$MODE" == "egress" ]]; then
  if $DEV; then echo "--mode egress has no --dev"; exit 1; fi
  [[ -n "$EGRESS_LISTEN" && -n "$EGRESS_SOURCES" ]] || { echo "--mode egress requires --listen <ip> and --sources <cidr,...>"; exit 1; }
elif [[ -n "$EGRESS_LISTEN$EGRESS_SOURCES$EGRESS_PUBLIC_IFACE$SANDBOX_ROUTE_VIA" ]]; then
  echo "--listen, --sources, --public-iface and --sandbox-route-via are for --mode egress"; exit 1
fi
case "$RUNTIME" in kata|gvisor|runc) ;; *) echo "--runtime must be kata, gvisor or runc"; exit 1 ;; esac
if $DEV; then MODE="hybrid"; fi
if $DEV && [[ "$RUNTIME" == "kata" ]]; then echo "--dev cannot run Kata; use --runtime gvisor or runc"; exit 1; fi
case "$NETWORK" in macvlan|routed) ;; *) echo "--network must be macvlan or routed"; exit 1 ;; esac
if [[ "$NETWORK" == "routed" && ( "$MODE" != "agent" || $DEV == true ) ]]; then
  echo "--network routed needs --mode agent: the controller and the worker are separate servers"; exit 1
fi
if [[ -n "$EGRESS_IP" && "$MODE" != "agent" ]]; then echo "--egress is for --mode agent"; exit 1; fi
if [[ -n "$EGRESS_IP" && ! "$EGRESS_IP" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "--egress takes an IPv4 address"; exit 1
fi
if [[ -n "$DEV_BIND" && $DEV == false && "$MODE" != "agent" ]]; then
  echo "--bind is for --dev and --mode agent (a controller listens on its VPN address)"; exit 1
fi
if [[ "$MODE" == "agent" && -z "$CONTROLLER_IP" ]]; then
  echo "--mode agent requires --controller <ip>"; exit 1
fi
# "server" below = anything that runs the controller (hybrid or controller)
IS_SERVER=$([[ "$MODE" == "hybrid" || "$MODE" == "controller" ]] && echo true || echo false)

NORDKRAFT_DIR="/etc/nordkraft"
NORDKRAFT_DATA="/var/lib/nordkraft"
NORDKRAFT_LOG="/var/log/nordkraft"
DB_NAME="nordkraft"
DB_USER="nordkraft"
WG_INTERFACE="wg0"
WG_PORT="51820"
API_PORT="8001"
VPN_SERVER_IP="172.20.0.254"
GITHUB_REPO="ft-karlsson/nordkraft-io-garage-cloud"
# Upstream containerd: Ubuntu's package (2.2.1) predates the mount-manager fixes the
# EROFS snapshotter's block mode needs (>= 2.2.3). The package stays installed for its
# unit and shims; the upstream binary takes over via a systemd drop-in. 2.3 is the LTS
# line: 2.2 saw no release after 2.2.10 (Oct 2026) and missed the Dec 2026 fixes.
CONTAINERD_VERSION="2.3.8"
NERDCTL_VERSION="2.4.3"
# Upstream runc over Ubuntu's 1.3.x: the 1.3 branch is unsupported upstream and gets no
# more CVE fixes (CVE-2026-151720, Dec 2026, was the first it missed). It goes to
# /usr/local/sbin, which the containerd unit's PATH searches before /usr/sbin, so the
# shims pick it up; the package stays installed for rollback.
RUNC_VERSION="1.5.4"
# Fixed size of every container's own writable layer (not the volume). See setup/VOLUME_QUOTAS.md
ROOTFS_SIZE="${ROOTFS_SIZE:-4GiB}"
# CNI plugins 1.6.0-1.8.0 carried a portmap flaw (CVE-2025-67499, nftables backend only).
CNI_VERSION="1.10.0"
# Kata 4.x ships two tarballs: kata-static-* is the Rust runtime (runtime-rs, default since
# 4.0); kata-go-static-* is the Go shim (containerd-shim-kata-v2) this installer configures.
KATA_VERSION="4.4.0"
# gVisor releases are named by date. One archive holds runsc and its helpers.
GVISOR_VERSION="${GVISOR_VERSION:-20261207}"

# The interface a destination is reached through. `ip route get` prints "dev <name>"
# as its second pair for an on-link address and as its third for one behind a gateway.
route_dev() { ip -o route get "$1" | awk '{for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit }}'; }

GREEN='\033[0;32m'; YELLOW='\033[1;33m'; RED='\033[0;31m'; BLUE='\033[0;34m'; NC='\033[0m'
log()     { echo -e "${GREEN}[nordkraft]${NC} $1"; }
warn()    { echo -e "${YELLOW}[warning]${NC} $1"; }
error()   { echo -e "${RED}[error]${NC} $1"; exit 1; }
section() { echo -e "\n${BLUE}━━━ $1 ━━━${NC}"; }

# =============================================================================
section "Preflight"
# =============================================================================
[[ $EUID -eq 0 ]] || error "Run as root: sudo bash install-node.sh ..."
grep -qi ubuntu /etc/os-release || error "Nordkraft nodes run on Ubuntu 22.04 / 24.04"
if $USE_SYSTEMD && ! systemctl is-system-running --quiet 2>/dev/null \
   && [[ "$(systemctl is-system-running 2>/dev/null)" != "degraded" ]]; then
  warn "systemd is not running here — continuing with --no-systemd"
  USE_SYSTEMD=false
fi
# svc <enable-now|restart|daemon-reload> <unit>
svc() {
  if $USE_SYSTEMD; then
    case "$1" in
      enable-now)    systemctl enable --now "$2" ;;
      restart)       systemctl restart "$2" ;;
      daemon-reload) systemctl daemon-reload ;;
    esac
  fi
}

ARCH=$(uname -m)
case "$ARCH" in
  x86_64)  BINARY_ARCH="x86_64";  GO_ARCH="amd64" ;;
  aarch64) BINARY_ARCH="aarch64"; GO_ARCH="arm64" ;;
  *) error "Unsupported architecture: $ARCH" ;;
esac
NODE_ID="${NODE_ID:-$(hostname)}"
if $DEV; then NODE_ID="dev-node"; fi

# Dev bind address: 127.0.0.1 on a real machine; 0.0.0.0 inside a VM such as
# OrbStack, where published ports (iptables DNAT, not sockets) are only
# reachable from the host by the VM's own address.
IN_ORBSTACK=false
if grep -qi orbstack /proc/version 2>/dev/null || [[ -d /opt/orbstack-guest ]]; then IN_ORBSTACK=true; fi
if $DEV && [[ -z "$DEV_BIND" ]]; then
  if $IN_ORBSTACK; then DEV_BIND="0.0.0.0"; else DEV_BIND="127.0.0.1"; fi
fi
log "Mode: ${MODE}$($DEV && echo ' (dev)')   Arch: ${ARCH}   Node: ${NODE_ID}$($IN_ORBSTACK && echo '   (OrbStack VM)')"

if $RESET; then
  $DEV || error "--reset only works with --dev"
  [[ -f "${NORDKRAFT_DIR}/config.env" && -x /usr/local/bin/nordkraft-node ]] || error "--reset: no dev node installed here yet"
  section "Dev reset"
  if $USE_SYSTEMD; then systemctl stop nordkraft-node || true; fi
  ( set -a; . "${NORDKRAFT_DIR}/config.env"; set +a; /usr/local/bin/nordkraft-node --dev --reset )
  if $USE_SYSTEMD; then systemctl start nordkraft-node; sleep 2; fi
  log "Dev node reset — empty database, no containers"
  exit 0
fi

# =============================================================================
# The egress server is not a node: no containerd, no database, no API. It gets
# its own short path and the script ends there.
# =============================================================================
if [[ "$MODE" == "egress" ]]; then
  section "Egress: packages"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq curl jq nftables chrony file >/dev/null

  section "Egress: nordkraft-egressd"
  if [[ -n "$BUILD_FROM" ]]; then
    [[ -f "$BUILD_FROM/nordkraft-egressd/Cargo.toml" ]] || error "--build-from: $BUILD_FROM/nordkraft-egressd/Cargo.toml not found"
    apt-get install -y -qq build-essential >/dev/null
    BUILD_USER="${SUDO_USER:-root}"
    BUILD_HOME=$(getent passwd "$BUILD_USER" | cut -d: -f6)
    if [[ ! -x "$BUILD_HOME/.cargo/bin/cargo" ]]; then
      log "Installing rustup for $BUILD_USER..."
      sudo -u "$BUILD_USER" -H bash -c 'curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal' >/dev/null
    fi
    TARGET_DIR="/var/tmp/nordkraft-egressd-build"
    mkdir -p "$TARGET_DIR" && chown "$BUILD_USER" "$TARGET_DIR"
    sudo -u "$BUILD_USER" -H bash -c "cd '$BUILD_FROM/nordkraft-egressd' && CARGO_TARGET_DIR='$TARGET_DIR' '$BUILD_HOME/.cargo/bin/cargo' build --release 2>&1 | tail -3"
    LOCAL_BINARY="$TARGET_DIR/release/nordkraft-egressd"
    [[ -x "$LOCAL_BINARY" ]] || error "build failed — see output above"
  fi
  if [[ -n "$LOCAL_BINARY" ]]; then
    file "$LOCAL_BINARY" | grep -q "ELF.*${ARCH/x86_64/x86-64}" \
      || error "--binary $LOCAL_BINARY is not a Linux $ARCH executable"
    install -m 755 "$LOCAL_BINARY" /usr/local/bin/nordkraft-egressd
  else
    if [[ "$NORDKRAFT_VERSION" == "latest" ]]; then
      NORDKRAFT_VERSION=$(curl -fsSL "https://api.github.com/repos/${GITHUB_REPO}/releases/latest" | jq -r '.tag_name')
    fi
    EGRESSD_URL="https://github.com/${GITHUB_REPO}/releases/download/${NORDKRAFT_VERSION}/nordkraft-egressd-linux-${BINARY_ARCH}"
    log "Downloading nordkraft-egressd ${NORDKRAFT_VERSION}..."
    curl -fsSL "$EGRESSD_URL" -o /tmp/egressd-new
    curl -fsSL "${EGRESSD_URL}.sha256" -o /tmp/egressd-new.sha256
    [[ "$(awk '{print $1}' /tmp/egressd-new.sha256)" == "$(sha256sum /tmp/egressd-new | awk '{print $1}')" ]] || error "Checksum mismatch"
    install -m 755 /tmp/egressd-new /usr/local/bin/nordkraft-egressd
    rm -f /tmp/egressd-new /tmp/egressd-new.sha256
  fi
  log "Installed $(/usr/local/bin/nordkraft-egressd --version)"

  section "Egress: configuration"
  [[ -n "$EGRESS_PUBLIC_IFACE" ]] || EGRESS_PUBLIC_IFACE=$(route_dev 1.1.1.1)
  ip -4 -o addr show | awk '{print $4}' | cut -d/ -f1 | grep -qx "$EGRESS_LISTEN" \
    || error "--listen $EGRESS_LISTEN is not an address of this server"
  mkdir -p "$NORDKRAFT_DIR" && chmod 750 "$NORDKRAFT_DIR"
  cat > "${NORDKRAFT_DIR}/egress.env" <<ENVFILE
# Nordkraft EGRESS — generated by install-node.sh --mode egress
# This server's address on the private network: DNS is answered here, with this address.
EGRESS_LISTEN=${EGRESS_LISTEN}
# Who may use the way out: the sandbox range and the workers' own addresses.
EGRESS_SOURCES=${EGRESS_SOURCES}
# Outgoing connections leave through this interface only.
EGRESS_PUBLIC_IFACE=${EGRESS_PUBLIC_IFACE}
ENVFILE
  # The rule that sends every TCP port a sandbox dials here to the one listener,
  # rendered by the daemon from the same file so the two cannot disagree.
  ( set -a; . "${NORDKRAFT_DIR}/egress.env"; set +a; /usr/local/bin/nordkraft-egressd --print-nft ) > "${NORDKRAFT_DIR}/egress.nft"
  nft -c -f "${NORDKRAFT_DIR}/egress.nft" || error "generated nft rules do not load"

  # A proxy, never a router: nothing is forwarded through this server.
  echo "net.ipv4.ip_forward = 0" > /etc/sysctl.d/60-nordkraft-forward.conf
  sysctl -q -w net.ipv4.ip_forward=0

  # A worker with no path out has no other source of time.
  mkdir -p /etc/chrony/conf.d
  { echo "# Nordkraft: serve time to the installation's private network"
    for src in ${EGRESS_SOURCES//,/ }; do echo "allow ${src}"; done
  } > /etc/chrony/conf.d/nordkraft.conf
  svc restart chrony

  ROUTE_PRE=""
  if [[ -n "$SANDBOX_ROUTE_VIA" ]]; then
    # Answers to sandboxes go back through the worker that hosts them. One worker,
    # one static route; the controller publishes the real table from phase 1 on.
    ROUTE_PRE="ExecStartPre=+/usr/sbin/ip route replace 172.21.0.0/16 via ${SANDBOX_ROUTE_VIA}"
  fi
  cat > /etc/systemd/system/nordkraft-egressd.service <<UNITFILE
[Unit]
Description=Nordkraft egress (the installation's one way out)
After=network-online.target nftables.service
Wants=network-online.target

[Service]
EnvironmentFile=${NORDKRAFT_DIR}/egress.env
ExecStartPre=+/usr/sbin/nft -f ${NORDKRAFT_DIR}/egress.nft
${ROUTE_PRE}
ExecStart=/usr/local/bin/nordkraft-egressd
Restart=always
RestartSec=2
# Port 53 and binding to the public interface, and nothing else.
DynamicUser=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_NET_RAW
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_NET_RAW
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNITFILE
  svc daemon-reload
  svc enable-now nordkraft-egressd
  if $USE_SYSTEMD; then systemctl restart nordkraft-egressd; fi

  section "Done"
  log "Egress on ${EGRESS_LISTEN}: DNS :53, every TCP port to the proxy, out via ${EGRESS_PUBLIC_IFACE}"
  log "Sources: ${EGRESS_SOURCES}"
  log "Audit log: journalctl -u nordkraft-egressd -o cat -f"
  log "Workers use it with: install-node.sh --mode agent --network routed --egress ${EGRESS_LISTEN}"
  exit 0
fi

# =============================================================================
section "Phase 1: Packages"
# =============================================================================
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
PKGS=(curl jq uuid-runtime ca-certificates containerd iptables file zstd xfsprogs erofs-utils)
if $IS_SERVER; then PKGS+=(postgresql postgresql-client); fi
if ! $DEV; then PKGS+=(wireguard wireguard-tools nftables); fi
apt-get install -y -qq "${PKGS[@]}"
log "Packages installed"

# --- containerd (upstream binary over the Ubuntu package) --------------------
CONTAINERD_CHANGED=false
if ! $DEV && [[ "$(/usr/local/bin/containerd --version 2>/dev/null | awk '{print $3}')" != "v${CONTAINERD_VERSION}" ]]; then
  log "Installing containerd ${CONTAINERD_VERSION} to /usr/local/bin..."
  TMP=$(mktemp -d)
  curl -fsSL -o "$TMP/containerd.tar.gz" \
    "https://github.com/containerd/containerd/releases/download/v${CONTAINERD_VERSION}/containerd-${CONTAINERD_VERSION}-linux-${GO_ARCH}.tar.gz"
  curl -fsSL -o "$TMP/containerd.tar.gz.sha256sum" \
    "https://github.com/containerd/containerd/releases/download/v${CONTAINERD_VERSION}/containerd-${CONTAINERD_VERSION}-linux-${GO_ARCH}.tar.gz.sha256sum"
  (cd "$TMP" && sed "s/ .*/  containerd.tar.gz/" containerd.tar.gz.sha256sum | sha256sum -c - >/dev/null) \
    || error "containerd ${CONTAINERD_VERSION}: checksum mismatch"
  tar -xzf "$TMP/containerd.tar.gz" -C /usr/local   # bin/containerd, ctr, containerd-shim-runc-v2
  rm -rf "$TMP"
  mkdir -p /etc/systemd/system/containerd.service.d
  printf '[Service]\n# upstream containerd (EROFS block mode needs >= 2.2.3); Ubuntu package kept for rollback\nExecStart=\nExecStart=/usr/local/bin/containerd\n' \
    > /etc/systemd/system/containerd.service.d/upstream.conf
  svc daemon-reload
  CONTAINERD_CHANGED=true
fi
log "containerd $({ /usr/local/bin/containerd --version 2>/dev/null || containerd --version; } | awk '{print $3}')"

# --- runc (upstream binary over the Ubuntu package) ---------------------------
if [[ "$(/usr/local/sbin/runc --version 2>/dev/null | awk 'NR==1{print $3}')" != "${RUNC_VERSION}" ]]; then
  log "Installing runc ${RUNC_VERSION} to /usr/local/sbin..."
  TMP=$(mktemp -d)
  curl -fsSL -o "$TMP/runc.${GO_ARCH}" \
    "https://github.com/opencontainers/runc/releases/download/v${RUNC_VERSION}/runc.${GO_ARCH}"
  curl -fsSL -o "$TMP/runc.sha256sum" \
    "https://github.com/opencontainers/runc/releases/download/v${RUNC_VERSION}/runc.sha256sum"
  (cd "$TMP" && grep " runc.${GO_ARCH}\$" runc.sha256sum | sha256sum -c - >/dev/null) \
    || error "runc ${RUNC_VERSION}: checksum mismatch"
  install -m 0755 "$TMP/runc.${GO_ARCH}" /usr/local/sbin/runc
  rm -rf "$TMP"
fi
log "runc $(/usr/local/sbin/runc --version | awk 'NR==1{print $3}')"

# --- nerdctl ----------------------------------------------------------------
if [[ "$(nerdctl --version 2>/dev/null | awk '{print $3}')" != "${NERDCTL_VERSION}" ]]; then
  log "Installing nerdctl ${NERDCTL_VERSION}..."
  [[ -x /usr/local/bin/nerdctl ]] && cp -a /usr/local/bin/nerdctl "/usr/local/bin/nerdctl-$(nerdctl --version | awk '{print $3}')"
  curl -fsSL "https://github.com/containerd/nerdctl/releases/download/v${NERDCTL_VERSION}/nerdctl-${NERDCTL_VERSION}-linux-${GO_ARCH}.tar.gz" \
    | tar -xz -C /usr/local/bin/ nerdctl
fi
log "nerdctl $(nerdctl --version | awk '{print $3}')"

# --- CNI plugins (bridge, macvlan, host-local, portmap, firewall) ------------
# Run with no CNI_COMMAND, a plugin prints its about line to stderr: upstream builds say
# "CNI bridge plugin v1.10.0", Ubuntu's say "version unknown". Missing binary: no match.
cni_installed_version() { /opt/cni/bin/bridge 2>&1 </dev/null | awk 'NR==1{print $NF}'; }
if [[ "$(cni_installed_version)" != "v${CNI_VERSION}" ]]; then
  log "Installing CNI plugins ${CNI_VERSION}..."
  TMP=$(mktemp -d)
  CNI_TGZ="cni-plugins-linux-${GO_ARCH}-v${CNI_VERSION}.tgz"
  curl -fsSL -o "$TMP/$CNI_TGZ" \
    "https://github.com/containernetworking/plugins/releases/download/v${CNI_VERSION}/${CNI_TGZ}"
  curl -fsSL -o "$TMP/$CNI_TGZ.sha256" \
    "https://github.com/containernetworking/plugins/releases/download/v${CNI_VERSION}/${CNI_TGZ}.sha256"
  (cd "$TMP" && sha256sum -c "$CNI_TGZ.sha256" >/dev/null) \
    || error "CNI plugins ${CNI_VERSION}: checksum mismatch"
  mkdir -p /opt/cni/bin
  tar -xzf "$TMP/$CNI_TGZ" -C /opt/cni/bin/
  rm -rf "$TMP"
fi
# nerdctl searches /usr/lib/cni (Ubuntu's containernetworking-plugins, which podman pulls
# in) before /opt/cni/bin, so without this pin an old distro build silently wins.
mkdir -p /etc/nerdctl
if ! grep -qs '^cni_path' /etc/nerdctl/nerdctl.toml; then
  printf 'cni_path = "/opt/cni/bin"\n' >> /etc/nerdctl/nerdctl.toml
fi
log "CNI plugins $(cni_installed_version) in /opt/cni/bin"

# --- containerd config -------------------------------------------------------
mkdir -p /etc/containerd
if [[ ! -f /etc/containerd/config.toml ]]; then
  containerd config default > /etc/containerd/config.toml
fi
# EROFS snapshotter in block mode: each container's writable layer is a block file of
# ROOTFS_SIZE, so writes outside the volume cannot fill the node. The agent selects it
# with ROOTFS_SNAPSHOTTER=erofs. The transfer entries let `nerdctl pull --snapshotter erofs`
# unpack too (the agent itself pulls through `run`); listing them replaces the default, so
# overlayfs is listed as well.
if ! $DEV; then
  printf 'erofs\n' > /etc/modules-load.d/erofs.conf
  modprobe erofs || warn "erofs kernel module not available — rootfs limits off"
  # Older installs carry these settings at the end of config.toml (marked by the
  # comment below). New ones get a drop-in: containerd's default config has had an
  # erofs section of its own since 2.2, so the section's presence says nothing about
  # whether ours was written, and a second copy of a table is a parse error.
  EROFS_DROPIN=/etc/containerd/conf.d/50-nordkraft-erofs.toml
  if ! grep -q '^# EROFS snapshotter: fixed-size' /etc/containerd/config.toml; then
    if ! grep -Eq '^imports *=.*conf\.d' /etc/containerd/config.toml; then
      if grep -Eq '^imports *= *\[ *\]' /etc/containerd/config.toml; then
        sed -i -E "s|^imports *= *\[ *\]|imports = ['/etc/containerd/conf.d/*.toml']|" /etc/containerd/config.toml
      elif ! grep -Eq '^imports *=' /etc/containerd/config.toml; then
        sed -i "1a imports = ['/etc/containerd/conf.d/*.toml']" /etc/containerd/config.toml
      else
        warn "containerd config.toml has its own imports; add /etc/containerd/conf.d/*.toml or rootfs limits stay off"
      fi
      CONTAINERD_CHANGED=true
    fi
    mkdir -p /etc/containerd/conf.d
    cat > "${EROFS_DROPIN}.new" <<CONF
version = 3

# EROFS snapshotter: fixed-size writable layer per container. See setup/VOLUME_QUOTAS.md
[plugins."io.containerd.snapshotter.v1.erofs"]
  default_size = "${ROOTFS_SIZE}"

[plugins."io.containerd.transfer.v1.local"]
  [[plugins."io.containerd.transfer.v1.local".unpack_config]]
    platform = "linux/${GO_ARCH}"
    snapshotter = "overlayfs"
    differ = "walking"
  [[plugins."io.containerd.transfer.v1.local".unpack_config]]
    platform = "linux/${GO_ARCH}"
    snapshotter = "erofs"
    differ = "erofs"
CONF
    if cmp -s "${EROFS_DROPIN}.new" "$EROFS_DROPIN"; then
      rm -f "${EROFS_DROPIN}.new"
    else
      mv "${EROFS_DROPIN}.new" "$EROFS_DROPIN"
      CONTAINERD_CHANGED=true
    fi
  fi
fi
svc enable-now containerd
if $CONTAINERD_CHANGED; then
  svc restart containerd   # shims (KillMode=process) and their containers keep running
fi
log "containerd configured"

# --- Kata (optional, production isolation) -----------------------------------
if [[ "$RUNTIME" == "kata" ]]; then
  if [[ ! -x /opt/kata/bin/kata-runtime ]]; then
    log "Installing Kata Containers ${KATA_VERSION}..."
    apt-get install -y -qq zstd
    curl -fsSL -o /tmp/kata-static.tar.zst \
      "https://github.com/kata-containers/kata-containers/releases/download/${KATA_VERSION}/kata-go-static-${KATA_VERSION}-${GO_ARCH}.tar.zst"
    tar -I zstd -xf /tmp/kata-static.tar.zst -C /
    rm -f /tmp/kata-static.tar.zst
    ln -sf /opt/kata/bin/kata-runtime /usr/local/bin/
    ln -sf /opt/kata/bin/containerd-shim-kata-v2 /usr/local/bin/
    printf 'vhost\nvhost_net\nvhost_vsock\n' > /etc/modules-load.d/kata.conf
    modprobe vhost vhost_net vhost_vsock || warn "vhost modules not loaded (no KVM?)"
  fi
  if ! grep -q 'runtimes.kata' /etc/containerd/config.toml; then
    cat >> /etc/containerd/config.toml <<'EOF'

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
  runtime_type = "io.containerd.kata.v2"
  [plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata.options]
    ConfigPath = "/opt/kata/share/defaults/kata-containers/configuration.toml"
EOF
    svc restart containerd
  fi
  log "Kata Containers ready"
fi

# --- gVisor (optional, isolation without KVM) --------------------------------
# No containerd configuration: Nordkraft hands nerdctl the path to runsc, which runs
# it under containerd's ordinary shim. gVisor's own shim cannot open the log address
# nerdctl gives a detached container.
if [[ "$RUNTIME" == "gvisor" ]]; then
  if ! /usr/local/bin/runsc --version 2>/dev/null | grep -q "release-${GVISOR_VERSION}"; then
    log "Installing gVisor ${GVISOR_VERSION}..."
    apt-get install -y -qq zstd
    GVISOR_URL="https://storage.googleapis.com/gvisor/releases/release/${GVISOR_VERSION}/$(uname -m)"
    GVISOR_TMP=$(mktemp -d)
    curl -fsSL -o "${GVISOR_TMP}/gvisor.tar.zstd" "${GVISOR_URL}/gvisor.tar.zstd"
    curl -fsSL -o "${GVISOR_TMP}/gvisor.tar.zstd.sha512" "${GVISOR_URL}/gvisor.tar.zstd.sha512"
    (cd "$GVISOR_TMP" && sha512sum -c gvisor.tar.zstd.sha512) \
      || error "gVisor ${GVISOR_VERSION}: checksum does not match"
    tar --zstd -xf "${GVISOR_TMP}/gvisor.tar.zstd" -C /usr/local/bin
    rm -rf "$GVISOR_TMP"
  fi
  /usr/local/bin/runsc --version >/dev/null || error "runsc does not run on this machine"
  log "gVisor ready ($(/usr/local/bin/runsc --version | head -1))"
fi

# =============================================================================
section "Phase 2: Nordkraft binary"
# =============================================================================
if [[ -n "$BUILD_FROM" ]]; then
  [[ -f "$BUILD_FROM/container-api/Cargo.toml" ]] || error "--build-from: $BUILD_FROM/container-api/Cargo.toml not found (inside OrbStack your Mac home is at /Users/<you>, not ~)"
  log "Building container-api from $BUILD_FROM"
  # protobuf-compiler: containerd-client generates its gRPC bindings at build time
  apt-get install -y -qq build-essential pkg-config protobuf-compiler >/dev/null
  # The repo's .cargo/config.toml names cross-compiler binaries even for native
  # builds; point those names at the system toolchain.
  for t in gcc g++ ar; do ln -sf "/usr/bin/$t" "/usr/local/bin/${ARCH}-unknown-linux-gnu-$t"; done
  BUILD_USER="${SUDO_USER:-root}"
  BUILD_HOME=$(getent passwd "$BUILD_USER" | cut -d: -f6)
  if [[ ! -x "$BUILD_HOME/.cargo/bin/cargo" ]]; then
    log "Installing rustup for $BUILD_USER..."
    sudo -u "$BUILD_USER" -H bash -c 'curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal' >/dev/null
  fi
  # Separate target dir: the checkout may be shared with a macOS build.
  TARGET_DIR="/var/tmp/nordkraft-build"
  mkdir -p "$TARGET_DIR" && chown "$BUILD_USER" "$TARGET_DIR"
  sudo -u "$BUILD_USER" -H bash -c "cd '$BUILD_FROM/container-api' && CARGO_TARGET_DIR='$TARGET_DIR' '$BUILD_HOME/.cargo/bin/cargo' build --release 2>&1 | tail -3"
  LOCAL_BINARY="$TARGET_DIR/release/container-api"
  [[ -x "$LOCAL_BINARY" ]] || error "build failed — see output above"
  file "$LOCAL_BINARY" | grep -q "ELF" || error "$LOCAL_BINARY is not a Linux binary"
fi
if [[ -n "$LOCAL_BINARY" ]] && ! file "$LOCAL_BINARY" | grep -q "ELF.*${ARCH/x86_64/x86-64}"; then
  error "--binary $LOCAL_BINARY is not a Linux $ARCH executable: $(file -b "$LOCAL_BINARY" | cut -c1-60)"
fi
# =============================================================================
if [[ -n "$LOCAL_BINARY" ]]; then
  install -m 755 "$LOCAL_BINARY" /usr/local/bin/nordkraft-node
  log "Installed local binary → /usr/local/bin/nordkraft-node"
elif [[ -x /usr/local/bin/nordkraft-node && "$NORDKRAFT_VERSION" == "latest" && ! $FORCE ]]; then
  log "Binary already present ($(/usr/local/bin/nordkraft-node --version 2>/dev/null || echo unknown)) — keep"
else
  if [[ "$NORDKRAFT_VERSION" == "latest" ]]; then
    NORDKRAFT_VERSION=$(curl -fsSL "https://api.github.com/repos/${GITHUB_REPO}/releases/latest" | jq -r '.tag_name')
  fi
  BINARY_URL="https://github.com/${GITHUB_REPO}/releases/download/${NORDKRAFT_VERSION}/nordkraft-linux-${BINARY_ARCH}"
  log "Downloading ${NORDKRAFT_VERSION}..."
  curl -fsSL "$BINARY_URL" -o /tmp/nordkraft-new
  curl -fsSL "${BINARY_URL}.sha256" -o /tmp/nordkraft-new.sha256
  EXPECTED=$(awk '{print $1}' /tmp/nordkraft-new.sha256)
  ACTUAL=$(sha256sum /tmp/nordkraft-new | awk '{print $1}')
  [[ "$EXPECTED" == "$ACTUAL" ]] || error "Checksum mismatch"
  install -m 755 /tmp/nordkraft-new /usr/local/bin/nordkraft-node
  rm -f /tmp/nordkraft-new /tmp/nordkraft-new.sha256
  log "Installed ${NORDKRAFT_VERSION} → /usr/local/bin/nordkraft-node"
fi

mkdir -p "$NORDKRAFT_DIR" "$NORDKRAFT_DATA" "$NORDKRAFT_LOG"
chmod 750 "$NORDKRAFT_DIR"

# =============================================================================
# Phase 3: PostgreSQL (controller / hybrid only)
# =============================================================================
DATABASE_URL=""
if $IS_SERVER; then
  section "Phase 3: PostgreSQL"
  svc enable-now postgresql
  if $DEV; then
    DB_PASSWORD="nordkraft"
  elif [[ -f "${NORDKRAFT_DIR}/config.env" ]] && grep -q '^DATABASE_URL=' "${NORDKRAFT_DIR}/config.env"; then
    DB_PASSWORD=$(grep '^DATABASE_URL=' "${NORDKRAFT_DIR}/config.env" | sed -E 's#.*://[^:]+:([^@]+)@.*#\1#')
  else
    DB_PASSWORD=$(openssl rand -base64 32 | tr -dc 'a-zA-Z0-9' | head -c 32)
  fi

  sudo -u postgres psql -v ON_ERROR_STOP=1 <<SQL
DO \$\$ BEGIN
  IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '${DB_USER}') THEN
    CREATE USER ${DB_USER} WITH PASSWORD '${DB_PASSWORD}';
  ELSE
    ALTER USER ${DB_USER} WITH PASSWORD '${DB_PASSWORD}';
  END IF;
END \$\$;
SELECT 'CREATE DATABASE ${DB_NAME} OWNER ${DB_USER}'
WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = '${DB_NAME}')\gexec
GRANT ALL PRIVILEGES ON DATABASE ${DB_NAME} TO ${DB_USER};
SQL
  DATABASE_URL="postgres://${DB_USER}:${DB_PASSWORD}@localhost/${DB_NAME}"
  log "Database '${DB_NAME}' ready (schema is applied by the server on first start)"
fi

# =============================================================================
# Phase 4: WireGuard + NATS (production only)
# =============================================================================
WG_PUBLIC_KEY=""
if ! $DEV; then
  section "Phase 4: WireGuard"
  if [[ ! -f "${NORDKRAFT_DIR}/server.key" ]]; then
    WG_PRIVATE_KEY=$(wg genkey)
    echo "$WG_PRIVATE_KEY" > "${NORDKRAFT_DIR}/server.key"
    chmod 600 "${NORDKRAFT_DIR}/server.key"
  fi
  WG_PRIVATE_KEY=$(cat "${NORDKRAFT_DIR}/server.key")
  WG_PUBLIC_KEY=$(echo "$WG_PRIVATE_KEY" | wg pubkey)
  echo "$WG_PUBLIC_KEY" > "${NORDKRAFT_DIR}/server.pub"

  if $IS_SERVER; then
    if [[ ! -f "/etc/wireguard/${WG_INTERFACE}.conf" || $FORCE == true ]]; then
      cat > "/etc/wireguard/${WG_INTERFACE}.conf" <<EOF
[Interface]
PrivateKey = ${WG_PRIVATE_KEY}
Address = ${VPN_SERVER_IP}/16
ListenPort = ${WG_PORT}
PostUp   = nft add table inet filter; nft add chain inet filter forward { type filter hook forward priority 0 \; policy drop \; }
EOF
      chmod 600 "/etc/wireguard/${WG_INTERFACE}.conf"
    fi
    svc enable-now "wg-quick@${WG_INTERFACE}"
    log "WireGuard ${WG_INTERFACE} up on ${VPN_SERVER_IP}:${WG_PORT}"

    section "Phase 4b: NATS"
    if ! command -v nats-server >/dev/null; then
      NATS_VERSION=$(curl -fsSL https://api.github.com/repos/nats-io/nats-server/releases/latest | jq -r '.tag_name')
      curl -fsSL "https://github.com/nats-io/nats-server/releases/download/${NATS_VERSION}/nats-server-${NATS_VERSION}-linux-${GO_ARCH}.tar.gz" \
        | tar -xz --strip-components=1 -C /usr/local/bin/ "nats-server-${NATS_VERSION}-linux-${GO_ARCH}/nats-server"
    fi
    mkdir -p /etc/nats /var/lib/nats
    [[ -f /etc/nats/nats.conf ]] || cat > /etc/nats/nats.conf <<EOF
listen: 0.0.0.0:4222
http_port: 8222
jetstream { store_dir: /var/lib/nats, max_memory_store: 256MB, max_file_store: 1GB }
EOF
    cat > /etc/systemd/system/nats-server.service <<EOF
[Unit]
Description=NATS Server
After=network.target
[Service]
ExecStart=/usr/local/bin/nats-server -c /etc/nats/nats.conf
Restart=always
RestartSec=5
LimitNOFILE=65536
[Install]
WantedBy=multi-user.target
EOF
    svc daemon-reload
    svc enable-now nats-server
    log "NATS on :4222"
  else
    log "Agent WireGuard key: ${WG_PUBLIC_KEY}"
    log "Add this agent as a peer on the controller, then reach NATS at ${CONTROLLER_IP}:4222"
  fi
fi

# --- Forwarding and resolver --------------------------------------------------
# A controller forwards between the VPN and the nodes; a routed worker forwards for
# its sandboxes. Persist it: the node also switches it on at start, but only as a
# safety net.
if ! $DEV && { $IS_SERVER || [[ "$NETWORK" == "routed" ]]; }; then
  echo "net.ipv4.ip_forward = 1" > /etc/sysctl.d/60-nordkraft-forward.conf
  sysctl -q -w net.ipv4.ip_forward=1
  log "IPv4 forwarding on (persisted in /etc/sysctl.d/60-nordkraft-forward.conf)"
fi
# With an egress server, the node's own lookups take the same path as its sandboxes'.
if [[ -n "$EGRESS_IP" ]] && systemctl is-active --quiet systemd-resolved 2>/dev/null; then
  mkdir -p /etc/systemd/resolved.conf.d
  printf '[Resolve]\nDNS=%s\nDomains=~.\n' "$EGRESS_IP" > /etc/systemd/resolved.conf.d/nordkraft-egress.conf
  svc restart systemd-resolved
  log "Resolver: ${EGRESS_IP} (the egress server)"
fi

# =============================================================================
section "Phase 5: Config + service"
# =============================================================================
if [[ -f "${NORDKRAFT_DIR}/config.env" && $FORCE == false ]]; then
  warn "Keeping existing ${NORDKRAFT_DIR}/config.env (use --force to rewrite)"
else
  if $DEV; then
    cat > "${NORDKRAFT_DIR}/config.env" <<EOF
# Nordkraft DEV node — generated by install-node.sh --dev
# Everything that can reach ${DEV_BIND}:${API_PORT} is trusted as the dev user.
NODE_ID=${NODE_ID}
BIND_ADDRESS=${DEV_BIND}
BIND_PORT=${API_PORT}
DATABASE_URL=${DATABASE_URL}
BRIDGE_PUBLISH_ADDR=${DEV_BIND}
# What isolates containers: runc (the dev default) or gvisor.
RUNTIME=${RUNTIME}
$($IN_ORBSTACK && echo "PUBLIC_HOST=$(hostname).orb.local" || echo "# PUBLIC_HOST=<hostname or IP to print in URLs>")
# info: what changed. debug: every request, peer lookup and start-up check too.
# Rocket's own per-request lines stay off unless this names rocket (info,rocket=info).
RUST_LOG=info
EOF
    EXEC="/usr/local/bin/nordkraft-node --dev"
  elif $IS_SERVER; then
    cat > "${NORDKRAFT_DIR}/config.env" <<EOF
# Nordkraft node (${MODE}) — generated by install-node.sh
NORDKRAFT_MODE=${MODE}
NODE_ID=${NODE_ID}
BIND_ADDRESS=${VPN_SERVER_IP}
BIND_PORT=${API_PORT}
DATABASE_URL=${DATABASE_URL}
NATS_ENABLED=true
NATS_URL=nats://127.0.0.1:4222
WG_INTERFACE=${WG_INTERFACE}
# VPN traffic no generated nft rule accepts: drop (default) or audit (log only). See setup/CHILD_PEERS.md
VPN_DENY_MODE=drop
VPN_NETWORK=172.20.0.0/16
CONTAINER_NETWORK=172.21.0.0/16
NETWORK_MODE=macvlan
MACVLAN_INTERFACE=$(route_dev 1.1.1.1)
CONTROLLER_IP=${VPN_SERVER_IP}
ADMIN_API_KEY=$(openssl rand -hex 32)
ADMIN_ALLOWED_IPS=127.0.0.1,${VPN_SERVER_IP}
# What isolates containers on this node: kata | gvisor | runc. The node refuses to
# start if it cannot provide it; there is no fallback.
RUNTIME=${RUNTIME}
INGRESS_ENABLED=false
QUOTA_ENFORCED=false
# Per-volume disk limits (XFS project quotas): auto | required | off. See setup/VOLUME_QUOTAS.md
VOLUME_QUOTA=auto
# Fixed-size writable layer per container via the EROFS snapshotter (erofs | empty = unlimited)
ROOTFS_SNAPSHOTTER=erofs
# info: what changed. debug: every request, peer lookup and start-up check too.
# Rocket's own per-request lines stay off unless this names rocket (info,rocket=info).
RUST_LOG=info
EOF
    EXEC="/usr/local/bin/nordkraft-node"
  else
    cat > "${NORDKRAFT_DIR}/config.env" <<EOF
# Nordkraft AGENT (worker) — generated by install-node.sh
NORDKRAFT_MODE=agent
NODE_ID=${NODE_ID}
BIND_ADDRESS=${DEV_BIND:-0.0.0.0}
BIND_PORT=${API_PORT}
NATS_ENABLED=true
NATS_URL=nats://${CONTROLLER_IP}:4222
CONTROLLER_IP=${CONTROLLER_IP}
CONTROLLER_INTERNAL_IP=${CONTROLLER_IP}
VPN_NETWORK=172.20.0.0/16
CONTAINER_NETWORK=172.21.0.0/16
# How containers are networked: macvlan (a LAN segment per user) or routed (a link and
# a /32 route per sandbox, with this node as the router and firewall).
NETWORK_MODE=${NETWORK}
$([[ "$NETWORK" == "macvlan" ]] && echo "MACVLAN_INTERFACE=$(route_dev "$CONTROLLER_IP")" || echo "# MACVLAN_INTERFACE is not used in routed mode")
AGENT_INTERFACE=$(route_dev "$CONTROLLER_IP")
$([[ -n "$EGRESS_IP" ]] && echo "# The egress server: the only way out for sandboxes, and their resolver.
EGRESS_ADDRESS=${EGRESS_IP}" || echo "# EGRESS_ADDRESS=<ip>   set to send sandboxes out through an egress server only")
ADMIN_API_KEY=unused-on-agent
# What isolates containers on this node: kata | gvisor | runc. The node refuses to
# start if it cannot provide it; there is no fallback.
RUNTIME=${RUNTIME}
# Per-volume disk limits (XFS project quotas): auto | required | off. See setup/VOLUME_QUOTAS.md
VOLUME_QUOTA=auto
# Fixed-size writable layer per container via the EROFS snapshotter (erofs | empty = unlimited)
ROOTFS_SNAPSHOTTER=erofs
# info: what changed. debug: every request, peer lookup and start-up check too.
# Rocket's own per-request lines stay off unless this names rocket (info,rocket=info).
RUST_LOG=info
EOF
    EXEC="/usr/local/bin/nordkraft-node"
  fi
  chmod 640 "${NORDKRAFT_DIR}/config.env"
  log "Wrote ${NORDKRAFT_DIR}/config.env"
fi
: "${EXEC:=/usr/local/bin/nordkraft-node$($DEV && echo " --dev")}"

cat > /etc/systemd/system/nordkraft-node.service <<EOF
[Unit]
Description=Nordkraft node (${MODE}$($DEV && echo ', dev'))
After=network-online.target containerd.service$($IS_SERVER && echo ' postgresql.service')
Wants=containerd.service

[Service]
EnvironmentFile=${NORDKRAFT_DIR}/config.env
ExecStart=${EXEC}
Restart=always
RestartSec=3
User=root

[Install]
WantedBy=multi-user.target
EOF
if $USE_SYSTEMD; then
  systemctl daemon-reload
  systemctl enable nordkraft-node >/dev/null
  systemctl restart nordkraft-node
  sleep 2
  systemctl is-active --quiet nordkraft-node && log "nordkraft-node.service running" || warn "nordkraft-node.service not running — journalctl -u nordkraft-node -n 50"
else
  log "Unit written to /etc/systemd/system/nordkraft-node.service (not started: --no-systemd)"
  log "Start by hand:  set -a; . ${NORDKRAFT_DIR}/config.env; set +a; ${EXEC}"
fi

# =============================================================================
section "Done"
# =============================================================================
if $DEV; then
  cat <<EOF

  Dev node ready.

    API:         http://127.0.0.1:${API_PORT}/api
    Try it:      curl http://127.0.0.1:${API_PORT}/api/status
    CLI:         nordkraft config set-api http://127.0.0.1:${API_PORT}
                 nordkraft deploy nginx:alpine -p 80
    Reach it:    curl http://$($IN_ORBSTACK && echo "$(hostname).orb.local" || echo "127.0.0.1")
    Logs:        journalctl -u nordkraft-node -f
    Start over:  sudo bash install-node.sh --dev --reset

  No WireGuard, no auth: anything that can reach the port is the dev user.
  Keep it on 127.0.0.1 or a private network.

EOF
elif $IS_SERVER; then
  cat <<EOF

  Node ready (${MODE}).

    WireGuard:   ${VPN_SERVER_IP}:${WG_PORT}   pubkey ${WG_PUBLIC_KEY}
    API:         http://${VPN_SERVER_IP}:${API_PORT}/api   (WireGuard only)
    Config:      ${NORDKRAFT_DIR}/config.env
    Logs:        journalctl -u nordkraft-node -f

  Next: create the first user/invite (see setup/SETUP.md) and connect with
  the CLI: curl -fsSL https://install.nordkraft.io | sh -s NKINVITE-...

EOF
else
  cat <<EOF

  Agent ready — joins controller ${CONTROLLER_IP} over NATS.

    Config:      ${NORDKRAFT_DIR}/config.env
    Logs:        journalctl -u nordkraft-node -f

  On the controller, register this node in the 'nodes' table and add its
  WireGuard key (${WG_PUBLIC_KEY}) as a peer.

EOF
fi
