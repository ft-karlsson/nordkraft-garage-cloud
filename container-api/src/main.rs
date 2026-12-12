// main.rs - With pfSense firewall + HAProxy ingress + AGENT MACVLAN SETUP
#[macro_use]
extern crate rocket;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use tracing::{error, info, warn};

mod bootstrap;
mod config;
mod controller;
mod guards;
mod models;
mod routes;
mod services;
mod storage;
mod stream;

use config::AppConfig;
use controller::OrchestratorService;
use models::*;
use services::container_manager::ContainerManager;
use services::expose::ExposeConfig;
use services::expose_backend::{
    EdgeLimits, PfSenseExposeBackend, PublicPortBackend, SimulatedExposeBackend,
};
use services::haproxy_client::{DummyHAProxyClient, HAProxyClient, HAProxyClientTrait};
use services::nats_service::NatsService;
use services::peer_reconciler::{self, DenyMode, PeerReconciler};
use services::peer_resolver::PeerCache;
use services::pfsense_client::{DummyPfSenseClient, PfSenseClient, PfSenseClientTrait};
use services::route_manager::StaticRouteManager;

use crate::services::event_store::{start_event_collector, EventStore};
use crate::services::macvlan_manager::MacvlanManager;
use crate::services::route_manager::RouteReconciler;

use rocket::serde::{json::Json, Deserialize};

// ============= DATABASE =============

/// Database pool managed via Rocket State (no rocket_db_pools dependency)
pub type DbPool = PgPool;

// ============= APP STATE =============

pub struct AppState {
    pub config: AppConfig,
    pub container_manager: Arc<ContainerManager>,
    pub route_manager: Arc<StaticRouteManager>,
    pub peer_cache: PeerCache,
    /// containerd client for exec/shell sessions (connects lazily).
    pub exec: Arc<stream::containerd_exec::ContainerdExec>,
}

impl AppState {
    pub fn new(config: AppConfig, peer_cache: PeerCache) -> Self {
        let container_manager = Arc::new(ContainerManager::new(&config));
        if config.mode.is_agent() {
            services::monitoring::set_isolation(
                config.runtime.as_str(),
                config.network_mode.as_str(),
            );
        }
        let route_manager = Arc::new(StaticRouteManager::new());
        let exec = stream::containerd_exec::ContainerdExec::new(
            &config.containerd_socket,
            &config.containerd_namespace,
        );
        let exec = Arc::new(
            if config.mode.is_agent() && config.runtime == config::Runtime::Gvisor {
                exec.with_gvisor(&config.runsc_path)
            } else {
                exec
            },
        );

        Self {
            config,
            container_manager,
            route_manager,
            peer_cache,
            exec,
        }
    }

    pub async fn get_user_by_public_key(&self, public_key: &str, pool: &PgPool) -> Option<User> {
        // Dev mode shortcut
        if self.config.dev_mode && public_key == self.config.dev_user_public_key {
            return Some(User {
                id: "dev-user-id".to_string(),
                email: "dev@example.com".to_string(),
                full_name: "Development User".to_string(),
                wireguard_public_key: public_key.to_string(),
                wireguard_ip: "172.20.0.99".to_string(),
                plan_id: "dev-plan".to_string(),
                account_status: "active".to_string(),
                allowed_actions: vec![
                    "deploy".to_string(),
                    "list".to_string(),
                    "delete".to_string(),
                    "stop".to_string(),
                ],
                primary_garage_id: crate::bootstrap::DEV_GARAGE_ID.to_string(),
                user_slot: Some(99),
            });
        }

        // Production lookup
        let result = sqlx::query(
            "SELECT id, email, full_name, wireguard_public_key, wireguard_ip, 
                    plan_id, account_status, primary_garage_id, user_slot 
             FROM users 
             WHERE wireguard_public_key = $1 AND account_status = 'active'",
        )
        .bind(public_key)
        .fetch_optional(pool)
        .await
        .ok()?;

        result.map(|row| User {
            id: row.get("id"),
            email: row.get("email"),
            full_name: row.get("full_name"),
            wireguard_public_key: row.get("wireguard_public_key"),
            wireguard_ip: row.get("wireguard_ip"),
            plan_id: row.get("plan_id"),
            account_status: row.get("account_status"),
            allowed_actions: vec![
                "deploy".to_string(),
                "list".to_string(),
                "stop".to_string(),
                "delete".to_string(),
            ],
            primary_garage_id: row.get("primary_garage_id"),
            user_slot: row.get("user_slot"),
        })
    }
}

// ============= PFSENSE CLIENT INIT =============

fn init_pfsense_client() -> Arc<dyn PfSenseClientTrait> {
    let pfsense_url = std::env::var("PFSENSE_API_URL").ok();
    let pfsense_key = std::env::var("PFSENSE_API_KEY").ok();
    // Log whether the key is configured — never log the value itself.
    info!(
        "pfSense API key configured: {}",
        pfsense_key.as_deref().is_some_and(|k| !k.is_empty())
    );
    let pfsense_interface =
        std::env::var("PFSENSE_WAN_INTERFACE").unwrap_or_else(|_| "wan".to_string());
    let pfsense_verify_ssl = std::env::var("PFSENSE_VERIFY_SSL")
        .map(|v| v == "true")
        .unwrap_or(false);

    match (pfsense_url, pfsense_key) {
        (Some(url), Some(key)) if !url.is_empty() && !key.is_empty() => {
            match PfSenseClient::new(url, key, pfsense_interface, pfsense_verify_ssl) {
                Ok(client) => {
                    info!("✅ pfSense API client initialized");
                    let client = Arc::new(client);
                    // One non-blocking probe: which REST API package answers.
                    let probe = client.clone();
                    tokio::spawn(async move { probe.log_restapi_version().await });
                    client as Arc<dyn PfSenseClientTrait>
                }
                Err(e) => {
                    warn!("⚠️ Failed to initialize pfSense client: {}", e);
                    Arc::new(DummyPfSenseClient::new()) as Arc<dyn PfSenseClientTrait>
                }
            }
        }
        _ => {
            info!("ℹ️ pfSense API not configured - firewall rules require manual management");
            Arc::new(DummyPfSenseClient::new()) as Arc<dyn PfSenseClientTrait>
        }
    }
}

// ============= HAPROXY CLIENT INIT =============

fn init_haproxy_client(_config: &AppConfig) -> Arc<dyn HAProxyClientTrait> {
    // Check if ingress is enabled
    let ingress_enabled = std::env::var("INGRESS_ENABLED")
        .map(|v| v == "true")
        .unwrap_or(false);

    if !ingress_enabled {
        info!("🚪 Ingress disabled, using dummy HAProxy client");
        let base_domain =
            std::env::var("INGRESS_BASE_DOMAIN").unwrap_or_else(|_| "example.dk".to_string());
        let public_ip =
            std::env::var("INGRESS_PUBLIC_IP").unwrap_or_else(|_| "203.0.113.1".to_string());
        return Arc::new(DummyHAProxyClient::new(base_domain, public_ip));
    }

    let pfsense_url = std::env::var("PFSENSE_API_URL").ok();
    let pfsense_key = std::env::var("PFSENSE_API_KEY").ok();
    let base_domain =
        std::env::var("INGRESS_BASE_DOMAIN").unwrap_or_else(|_| "example.dk".to_string());
    let public_ip =
        std::env::var("INGRESS_PUBLIC_IP").unwrap_or_else(|_| "203.0.113.1".to_string());
    let http_frontend =
        std::env::var("HAPROXY_HTTP_FRONTEND").unwrap_or_else(|_| "http_frontend".to_string());
    let https_frontend =
        std::env::var("HAPROXY_HTTPS_FRONTEND").unwrap_or_else(|_| "https_frontend".to_string());

    match (pfsense_url, pfsense_key) {
        (Some(url), Some(key)) if !url.is_empty() && !key.is_empty() => {
            match HAProxyClient::new(
                url,
                key,
                base_domain.clone(),
                public_ip.clone(),
                http_frontend,
                https_frontend,
            ) {
                Ok(client) => {
                    info!(
                        "✅ HAProxy client initialized for ingress: *.{}",
                        base_domain
                    );
                    Arc::new(client) as Arc<dyn HAProxyClientTrait>
                }
                Err(e) => {
                    error!("❌ Failed to create HAProxy client: {}", e);
                    Arc::new(DummyHAProxyClient::new(base_domain, public_ip))
                }
            }
        }
        _ => {
            warn!("⚠️ Ingress enabled but pfSense API not configured");
            Arc::new(DummyHAProxyClient::new(base_domain, public_ip))
        }
    }
}

// ============= EXPOSE (PUBLIC TCP PORTS) INIT =============

/// Resolve `nordkraft expose` settings and pick the edge backend: pfSense +
/// HAProxy when ingress and the pfSense API are configured, a recording
/// backend in dev mode, and "not enabled" otherwise.
fn init_expose(
    config: &AppConfig,
    pfsense: &Arc<dyn PfSenseClientTrait>,
) -> (ExposeConfig, Arc<dyn PublicPortBackend>) {
    let cfg = ExposeConfig::from_env(config.dev_mode);
    let simulated = || Arc::new(SimulatedExposeBackend::new()) as Arc<dyn PublicPortBackend>;

    if !cfg.enabled {
        info!("🔌 Public ports (expose) disabled");
        return (cfg, simulated());
    }
    if cfg.simulated {
        info!(
            "🔌 Public ports (expose) enabled with a SIMULATED edge (dev mode): nothing is opened"
        );
        return (cfg, simulated());
    }

    let url = std::env::var("PFSENSE_API_URL").unwrap_or_default();
    let key = std::env::var("PFSENSE_API_KEY").unwrap_or_default();
    let wan = std::env::var("PFSENSE_WAN_INTERFACE").unwrap_or_else(|_| "wan".to_string());
    // The public address, sent as a `custom` listen address: the one shape every
    // REST API version accepts. An interface reference (`wan_ipv4`) can be set
    // instead on REST API ≥ 2.11.
    let listen = std::env::var("EXPOSE_LISTEN_ADDRESS").unwrap_or_else(|_| cfg.public_ip.clone());
    let verify = std::env::var("PFSENSE_VERIFY_SSL")
        .map(|v| v == "true")
        .unwrap_or(false);

    match services::pfsense_client::build_http_client(verify) {
        Ok(client) => {
            info!(
                "🔌 Public ports (expose) enabled: {} ports {}-{}, SNI port {}, listen {}, public: {}",
                cfg.domain,
                cfg.port_min,
                cfg.port_max,
                cfg.sni_port,
                listen,
                if cfg.allow_public { "allowed" } else { "off" }
            );
            let backend = PfSenseExposeBackend::new(
                client,
                url,
                key,
                wan,
                listen,
                cfg.public_ip.clone(),
                cfg.sni_port,
                EdgeLimits::from_env(),
                Arc::clone(pfsense),
            );
            (cfg, Arc::new(backend) as Arc<dyn PublicPortBackend>)
        }
        Err(e) => {
            error!("❌ Public ports (expose) DISABLED: HTTP client: {}", e);
            let mut cfg = cfg;
            cfg.enabled = false;
            (cfg, simulated())
        }
    }
}

// ============= CUSTOM DOMAINS INIT =============

struct CustomDomainsInit {
    routes_config: routes::domains::CustomDomainsConfig,
    challenge_store: services::acme_manager::ChallengeStore,
    dns_verifier: Arc<dyn services::dns_verifier::DnsVerifierTrait>,
    acme_manager: Option<Arc<services::acme_manager::AcmeManager>>,
    reconciler_settings: services::domain_reconciler::DomainReconcilerSettings,
    challenge_addr: String,
}

/// Resolve custom-domain (BYO domain) configuration from the environment.
/// Enabled only when CUSTOM_DOMAINS_ENABLED=true AND ingress is configured
/// AND an ACME contact email is set — anything less runs disabled rather
/// than half-working.
fn init_custom_domains(config: &AppConfig) -> CustomDomainsInit {
    let requested = std::env::var("CUSTOM_DOMAINS_ENABLED")
        .map(|v| v == "true")
        .unwrap_or(false);
    let ingress_enabled = std::env::var("INGRESS_ENABLED")
        .map(|v| v == "true")
        .unwrap_or(false);

    let base_domain =
        std::env::var("INGRESS_BASE_DOMAIN").unwrap_or_else(|_| "example.dk".to_string());
    let public_ip =
        std::env::var("INGRESS_PUBLIC_IP").unwrap_or_else(|_| "203.0.113.1".to_string());
    let contact_email = std::env::var("ACME_CONTACT_EMAIL").unwrap_or_default();
    let staging = std::env::var("ACME_STAGING")
        .map(|v| v == "true")
        .unwrap_or(false);

    let mut enabled = requested;
    if requested && !ingress_enabled && !config.dev_mode {
        error!("❌ CUSTOM_DOMAINS_ENABLED=true requires INGRESS_ENABLED=true — custom domains DISABLED");
        enabled = false;
    }
    if requested && contact_email.is_empty() && !config.dev_mode {
        error!(
            "❌ CUSTOM_DOMAINS_ENABLED=true requires ACME_CONTACT_EMAIL — custom domains DISABLED"
        );
        enabled = false;
    }

    let challenge_store = services::acme_manager::ChallengeStore::new();

    let dns_verifier: Arc<dyn services::dns_verifier::DnsVerifierTrait> = if config.dev_mode {
        Arc::new(services::dns_verifier::DummyDnsVerifier)
    } else {
        Arc::new(services::dns_verifier::DnsVerifier::new())
    };

    let acme_manager = if enabled {
        Some(Arc::new(services::acme_manager::AcmeManager::new(
            contact_email,
            staging,
            challenge_store.clone(),
        )))
    } else {
        None
    };

    let max_domains_per_user = std::env::var("CUSTOM_DOMAINS_MAX_PER_USER")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);

    let reconciler_settings = services::domain_reconciler::DomainReconcilerSettings {
        interval_seconds: std::env::var("CUSTOM_DOMAINS_RECONCILE_INTERVAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60),
        public_ip: public_ip.clone(),
        degraded_grace_days: std::env::var("CUSTOM_DOMAINS_GRACE_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7),
        renew_before_days: std::env::var("CUSTOM_DOMAINS_RENEW_BEFORE_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30),
        active_recheck_seconds: std::env::var("CUSTOM_DOMAINS_RECHECK_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(86_400),
    };

    // Address of the DEDICATED challenge listener: a second socket in this
    // same process, bound on the LAN side so pfSense/HAProxy can reach it
    // directly, serving exactly one route (the ACME challenge). The main
    // API keeps its WireGuard-only bind untouched. This value is both the
    // listener's bind address and the HAProxy backend target.
    let challenge_addr = std::env::var("CUSTOM_DOMAINS_CHALLENGE_ADDR")
        .unwrap_or_else(|_| format!("{}:8801", config.controller_internal_ip));

    if enabled {
        info!(
            "🌍 Custom domains enabled (ACME: {}, max/user: {}, challenge addr: {})",
            if staging { "STAGING" } else { "production" },
            max_domains_per_user,
            challenge_addr
        );
    } else {
        info!("🌍 Custom domains disabled");
    }

    CustomDomainsInit {
        routes_config: routes::domains::CustomDomainsConfig {
            enabled,
            max_domains_per_user,
            public_ip,
            base_domain,
        },
        challenge_store,
        dns_verifier,
        acme_manager,
        reconciler_settings,
        challenge_addr,
    }
}

/// Split "ip:port" for the dedicated challenge listener.
fn parse_challenge_addr(addr: &str) -> Result<(String, u16), String> {
    let (ip, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| "expected ip:port".to_string())?;
    if ip.is_empty() {
        return Err("empty address".to_string());
    }
    let port: u16 = port_str
        .parse()
        .map_err(|e| format!("invalid port '{}': {}", port_str, e))?;
    Ok((ip.to_string(), port))
}

// ============= AGENT NETWORK SETUP =============

/// Ensure agent has all necessary routes for VPN traffic
async fn ensure_agent_vpn_routes(
    config: &AppConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Only do this on agent nodes
    if matches!(config.mode, config::OperationMode::Controller) {
        return Ok(());
    }

    info!("🔧 Setting up agent VPN return routes...");

    // Get config values with defaults
    let controller_ip = std::env::var("CONTROLLER_IP").unwrap_or_else(|_| "10.0.0.200".to_string());
    // AGENT_INTERFACE is what the installer writes; AGENT_NETWORK_INTERFACE is
    // the older name and still wins when set.
    let interface = std::env::var("AGENT_NETWORK_INTERFACE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config.agent_interface.clone());

    // VPN network route (for return traffic to VPN clients)
    add_route_if_missing(
        &config.vpn_network,
        &controller_ip,
        &interface,
        "VPN return route",
    )
    .await?;

    info!("✅ Agent VPN routes configured");
    info!(
        "   VPN {} via {} dev {}",
        config.vpn_network, controller_ip, interface
    );
    info!(
        "   Local network {} - already routable via {}",
        config.local_network, interface
    );
    Ok(())
}

async fn add_route_if_missing(
    network: &str,
    via: &str,
    dev: &str,
    description: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Check if route exists
    let check = tokio::process::Command::new("ip")
        .args(["route", "show", network])
        .output()
        .await?;

    if check.stdout.is_empty() {
        info!(
            "🔧 Adding route: {} ({}) via {} dev {}",
            network, description, via, dev
        );

        let result = tokio::process::Command::new("ip")
            .args(["route", "add", network, "via", via, "dev", dev])
            .output()
            .await?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            if !stderr.contains("File exists") {
                error!("Failed to add route for {}: {}", network, stderr);
                return Err(format!("Route addition failed: {}", stderr).into());
            }
        }

        info!("✅ Added route: {} via {} dev {}", network, via, dev);
    } else {
        info!("✅ Route already exists: {}", network);
    }

    Ok(())
}

// ============= AGENT MACVLAN SETUP (NEW!) =============

/// Ensure all per-tenant macvlan shims and routes exist on agent startup
/// This is CRITICAL for reboot survival - networks persist but shims don't.
/// Discovers all nk-tenant-* networks and recreates their shim interfaces + routes.
async fn ensure_agent_macvlan_setup(
    macvlan_manager: &MacvlanManager,
    config: &AppConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Only do this on agent/hybrid nodes that run containers
    if matches!(config.mode, config::OperationMode::Controller) {
        info!("⏭️ Skipping macvlan setup (controller mode)");
        return Ok(());
    }

    info!("🌐 Ensuring per-tenant macvlan setup on agent startup...");
    info!("   Recovering shim interfaces + routes after reboot");

    // Discover all nk-tenant-* networks and recreate their shims + routes
    match macvlan_manager.ensure_all_tenant_setups().await {
        Ok(count) => {
            info!("✅ Macvlan boot recovery: {} tenant networks ready", count);

            // Verify the setup
            match macvlan_manager.verify_setup().await {
                Ok(true) => info!("✅ Macvlan verification passed"),
                Ok(false) => {
                    warn!("⚠️ Macvlan verification found issues - containers may not be reachable")
                }
                Err(e) => warn!("⚠️ Could not verify macvlan setup: {}", e),
            }

            Ok(())
        }
        Err(e) => {
            error!("❌ Failed to setup macvlan: {}", e);
            error!("   Containers will exist but be UNREACHABLE!");
            // Don't panic - let the API start, but warn loudly
            // Admin can manually fix and containers will work
            Ok(())
        }
    }
}

// ============= MAIN =============

// ============= TENANT PROVISIONING =============
// WireGuard peers and the nftables ruleset are owned by the PeerReconciler
// (services/peer_reconciler.rs): the database is the desired state, `wg` and
// `nft` are converged to it at boot, every 5 minutes and on every kick. The
// admin endpoints below only change the DB's view and ask for a pass.

// ============= ADMIN API GUARD =============

/// Guard for admin endpoints: validates API key + source IP
pub struct AdminAuth;

#[rocket::async_trait]
impl<'r> rocket::request::FromRequest<'r> for AdminAuth {
    type Error = String;

    async fn from_request(
        request: &'r rocket::Request<'_>,
    ) -> rocket::request::Outcome<Self, Self::Error> {
        let app_state = match request.guard::<&rocket::State<AppState>>().await {
            rocket::request::Outcome::Success(s) => s,
            _ => {
                return rocket::request::Outcome::Error((
                    rocket::http::Status::InternalServerError,
                    "App state unavailable".to_string(),
                ))
            }
        };

        // Check API key
        let provided_key = request.headers().get_one("X-Admin-API-Key").unwrap_or("");
        if provided_key != app_state.config.admin_api_key {
            warn!("🚫 Admin API: invalid API key from {:?}", request.remote());
            return rocket::request::Outcome::Error((
                rocket::http::Status::Forbidden,
                "Invalid admin API key".to_string(),
            ));
        }

        // Check source IP
        let client_ip = request
            .remote()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default();

        if !app_state.config.admin_allowed_ips.contains(&client_ip) {
            warn!(
                "🚫 Admin API: blocked source IP {} (allowed: {:?})",
                client_ip, app_state.config.admin_allowed_ips
            );
            return rocket::request::Outcome::Error((
                rocket::http::Status::Forbidden,
                "Source IP not allowed".to_string(),
            ));
        }

        rocket::request::Outcome::Success(AdminAuth)
    }
}

// ============= ADMIN ROUTES =============

#[derive(Debug, Deserialize)]
struct TenantProvisionRequest {
    public_key: String,
    user_slot: u32,
}

#[derive(Debug, Deserialize)]
struct TenantDeprovisionRequest {
    public_key: String,
    user_slot: u32,
}

/// Called by signup-api after the users row is updated with the real key.
/// Runs one reconcile pass so the peer and its rules exist when this returns.
#[post("/admin/tenant/provision", data = "<req>")]
async fn admin_provision_tenant(
    _admin: AdminAuth,
    req: Json<TenantProvisionRequest>,
) -> Json<serde_json::Value> {
    let Some(rec) = peer_reconciler::global() else {
        return Json(serde_json::json!({
            "error": "no peer reconciler in this mode (dev or agent)",
        }));
    };
    let report = rec.reconcile_now().await;
    let key = &req.public_key;
    let present = report
        .wg_added
        .iter()
        .chain(report.wg_updated.iter())
        .any(|k| key.starts_with(k.trim_end_matches('…')));
    if report.errors.is_empty() {
        Json(serde_json::json!({
            "status": if present { "provisioned" } else { "converged" },
            "user_slot": req.user_slot,
            "vpn_ip": format!("172.20.0.{}", req.user_slot),
            "container_subnet": format!("172.21.{}.0/24", req.user_slot),
            "reconcile": report,
        }))
    } else {
        error!(
            "❌ Tenant provisioning (slot {}) reconcile errors: {:?}",
            req.user_slot, report.errors
        );
        Json(serde_json::json!({
            "error": format!("reconcile: {}", report.errors.join("; ")),
            "reconcile": report,
        }))
    }
}

/// Remove a tenant's peer now. The DB is the source of truth: if the users row
/// is still active, the next pass puts the peer back — suspend or delete the
/// row first (the purge endpoint does both).
#[post("/admin/tenant/deprovision", data = "<req>")]
async fn admin_deprovision_tenant(
    _admin: AdminAuth,
    req: Json<TenantDeprovisionRequest>,
    app_state: &rocket::State<AppState>,
) -> Json<serde_json::Value> {
    if let Err(e) =
        peer_reconciler::wg_remove_peer(&app_state.config.wg_interface, &req.public_key).await
    {
        warn!(
            "deprovision slot {}: wg remove: {} (continuing with reconcile)",
            req.user_slot, e
        );
    }
    let Some(rec) = peer_reconciler::global() else {
        return Json(serde_json::json!({
            "error": "no peer reconciler in this mode (dev or agent)",
        }));
    };
    let report = rec.reconcile_now().await;
    Json(serde_json::json!({
        "status": if report.errors.is_empty() { "deprovisioned" } else { "error" },
        "user_slot": req.user_slot,
        "reconcile": report,
        "note": "peers and rules follow the users row: a still-active row brings the peer back",
    }))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct TenantPurgeAdminRequest {
    user_id: String,
    /// Must repeat the user's email for a real purge, so an id typo cannot
    /// remove someone else.
    #[serde(default)]
    confirm_email: String,
    /// Defaults to true: report everything that would be removed, change nothing.
    #[serde(default = "default_true")]
    dry_run: bool,
}

/// Remove a tenant completely: ingress, custom domains, IPv6 firewall rules,
/// containers + volumes + volume backups on every node, WireGuard peer, nft
/// rule, then all DB rows. Dry run by default. Safe to re-run after a partial
/// failure; DB rows go only when every step succeeded. See services/tenant_purge.rs.
#[post("/admin/tenant/purge", data = "<req>")]
#[allow(clippy::too_many_arguments)] // Rocket guards, one per concern
async fn admin_purge_tenant(
    _admin: AdminAuth,
    req: Json<TenantPurgeAdminRequest>,
    app_state: &rocket::State<AppState>,
    orchestrator: &rocket::State<OrchestratorService>,
    pool: &rocket::State<PgPool>,
    haproxy: &rocket::State<Arc<dyn HAProxyClientTrait>>,
    pfsense: &rocket::State<Arc<dyn PfSenseClientTrait>>,
    expose: &rocket::State<Arc<dyn PublicPortBackend>>,
    mail: &rocket::State<services::mail_client::MailClient>,
) -> (rocket::http::Status, Json<serde_json::Value>) {
    use rocket::http::Status;
    use services::tenant_purge;

    let Some(_lock) = tenant_purge::try_lock() else {
        return (
            Status::Conflict,
            Json(serde_json::json!({ "error": "another purge is running" })),
        );
    };

    let target = match tenant_purge::load_target(pool.inner(), &req.user_id).await {
        Ok(t) => t,
        Err(e) => {
            return (
                Status::BadRequest,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
        }
    };

    let config = &app_state.config;
    let local_node =
        matches!(config.mode, config::OperationMode::Hybrid).then_some(config.node_id.as_str());

    let inv = match tenant_purge::inventory(pool.inner(), target, local_node).await {
        Ok(inv) => inv,
        Err(e) => {
            return (
                Status::InternalServerError,
                Json(serde_json::json!({ "error": format!("inventory failed: {}", e) })),
            )
        }
    };

    if req.dry_run {
        return (
            Status::Ok,
            Json(serde_json::json!({
                "status": "dry_run",
                "inventory": inv,
                "next": "repeat with \"dry_run\": false and \"confirm_email\" set to the user's email",
            })),
        );
    }

    if !req
        .confirm_email
        .trim()
        .eq_ignore_ascii_case(&inv.user.email)
    {
        return (
            Status::BadRequest,
            Json(serde_json::json!({
                "error": "confirm_email does not match the user's email; nothing changed",
            })),
        );
    }

    warn!(
        "🧨 Admin purge started: user {} (slot {})",
        inv.user.user_id, inv.user.user_slot
    );

    // Same path as the scheduled purge (services/account_deletion.rs).
    let deps = services::account_deletion::PurgeDeps {
        pool: pool.inner().clone(),
        haproxy: Arc::clone(haproxy.inner()),
        pfsense: Arc::clone(pfsense.inner()),
        expose: Arc::clone(expose.inner()),
        nats: orchestrator.nats_service.clone(),
        container_manager: Arc::clone(&app_state.container_manager),
        route_manager: Arc::clone(&app_state.route_manager),
        local_node: local_node.map(str::to_string),
        mail: mail.inner().clone(),
    };
    let report = match services::account_deletion::execute_purge(&deps, &inv).await {
        Ok(report) => report,
        Err((message, report)) => {
            error!(
                "❌ Admin purge incomplete for user {}: {:?}",
                inv.user.user_id, report.errors
            );
            return (
                Status::InternalServerError,
                Json(serde_json::json!({
                    "status": "incomplete",
                    "message": message,
                    "report": report,
                })),
            );
        }
    };
    // If the customer had asked to leave, this closes their request and
    // sends the last mail; for any other account it does nothing.
    services::account_deletion::finish_requested(&deps, &inv.user.user_id).await;

    warn!(
        "🧨 Admin purge complete: user {} (slot {})",
        inv.user.user_id, inv.user.user_slot
    );
    (
        Status::Ok,
        Json(serde_json::json!({
            "status": "purged",
            "user_id": inv.user.user_id,
            "user_slot": inv.user.user_slot,
            "report": report,
        })),
    )
}

/// Health check for admin API — shows active tenant count
#[get("/admin/tenants/status")]
async fn admin_tenants_status(
    _admin: AdminAuth,
    app_state: &rocket::State<AppState>,
) -> Json<serde_json::Value> {
    // Count current WireGuard peers
    let wg_output = tokio::process::Command::new("wg")
        .args(["show", &app_state.config.wg_interface, "peers"])
        .output()
        .await;

    let peer_count = wg_output
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
        .unwrap_or(0);

    // Count current nft rules
    let nft_output = tokio::process::Command::new("bash")
        .args([
            "-c",
            "nft list chain inet filter forward 2>/dev/null | grep -c 'tenant-'",
        ])
        .output()
        .await;

    let nft_count: usize = nft_output
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse()
                .unwrap_or(0)
        })
        .unwrap_or(0);

    let last_reconcile = match peer_reconciler::global() {
        Some(rec) => rec.last_report().await,
        None => None,
    };

    Json(serde_json::json!({
        "wireguard_peers": peer_count,
        "nftables_tenant_rules": nft_count,
        "wg_interface": app_state.config.wg_interface,
        "vpn_deny_mode": app_state.config.vpn_deny_mode,
        "last_reconcile": last_reconcile,
    }))
}

/// The nftables ruleset the database calls for right now, as `nft -f` text.
/// Rendered fresh, nothing applied: diff it against `nft list table inet filter`.
#[get("/admin/tenants/ruleset")]
async fn admin_tenants_ruleset(_admin: AdminAuth) -> (rocket::http::Status, String) {
    use rocket::http::Status;
    let Some(rec) = peer_reconciler::global() else {
        return (
            Status::NotFound,
            "no peer reconciler in this mode (dev or agent)\n".to_string(),
        );
    };
    match rec.render_current().await {
        Ok(text) => (Status::Ok, text),
        Err(e) => (
            Status::InternalServerError,
            format!("could not render ruleset: {}\n", e),
        ),
    }
}

#[launch]
async fn rocket() -> _ {
    // `container-api --dev` must set env defaults BEFORE config is read
    let args = bootstrap::parse_args();
    if args.dev {
        config::apply_dev_preset();
    }

    // RUST_LOG as usual, with two crates quieter unless RUST_LOG names them:
    // Rocket's per-request lines ("GET /api/nodes:", "Matched:", "Outcome:",
    // "Response succeeded") are info in Rocket, and sqlx reports every
    // "relation already exists, skipping" notice from the IF NOT EXISTS
    // migrations as info at each start.
    let mut filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
    for (krate, directive) in [
        ("rocket", "rocket=warn"),
        ("sqlx", "sqlx::postgres::notice=warn"),
    ] {
        if !filter.contains(krate) {
            filter = format!("{filter},{directive}");
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .init();

    let config = config::init_config();
    let dev = config.dev_mode;

    // =========================================================
    // DATABASE POOL - direct sqlx, no rocket_db_pools wrapper
    // =========================================================
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://nordkraft:nordkraft@localhost/nordkraft".to_string());

    let db_pool = match PgPool::connect(&database_url).await {
        Ok(pool) => {
            info!("✅ Database pool connected");
            pool
        }
        Err(e) => {
            if dev {
                error!("❌ Database connection failed: {}", e);
                error!("   DATABASE_URL={}", database_url);
                error!(
                    "   Dev mode needs a reachable Postgres — run scripts/install-node.sh --dev"
                );
                std::process::exit(1);
            }
            // In agent mode we don't need a DB, so warn but continue
            warn!("⚠️ Database connection failed: {} (OK for agent mode)", e);
            // Create a pool that will fail on use - agents don't need it
            PgPool::connect_lazy(&database_url).unwrap()
        }
    };

    // =========================================================
    // SCHEMA + DEV SEED — controller/hybrid only
    // Embedded schema is applied on an empty database; dev mode
    // additionally seeds the dev user/garage/node so deploy works.
    // =========================================================
    if args.reset {
        if !dev {
            error!(
                "❌ --reset only works together with --dev (refusing to wipe a production node)"
            );
            std::process::exit(2);
        }
        if let Err(e) = bootstrap::reset_dev(&db_pool, &config.container_runtime).await {
            error!("❌ Dev reset failed: {}", e);
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    if matches!(
        config.mode,
        config::OperationMode::Controller | config::OperationMode::Hybrid
    ) {
        match bootstrap::ensure_schema(&db_pool).await {
            Ok(true) => info!("✅ Database initialised"),
            Ok(false) => {}
            Err(e) => {
                error!("❌ Schema bootstrap failed: {}", e);
                if dev {
                    std::process::exit(1);
                }
            }
        }
        if let Err(e) = bootstrap::ensure_migrations(&db_pool).await {
            error!("❌ Migrations failed: {}", e);
            if dev {
                std::process::exit(1);
            }
        }
        if dev {
            if let Err(e) = bootstrap::seed_dev(&db_pool, &config).await {
                error!("❌ Dev seed failed: {}", e);
                std::process::exit(1);
            }
        }
    }

    // =========================================================
    // EMBEDDED PEER CACHE - replaces the separate auth-api
    // Calls `sudo wg show wg0` every 30 seconds to build the
    // VPN IP → WireGuard public key mapping in-process. Only where
    // customers are authenticated: an agent has no wg interface (and
    // no `wg`), so the refresh would just fail every 30 seconds.
    // =========================================================
    let wg_interface = std::env::var("WG_INTERFACE").unwrap_or_else(|_| "wg0".to_string());
    let peer_cache = PeerCache::new(&wg_interface);
    if !dev && !matches!(config.mode, config::OperationMode::Agent) {
        peer_cache.start().await;
    }

    // =========================================================
    // PEER RECONCILER — WireGuard peers + nftables from the DB
    // Boot recovery, 5-minute convergence and on-demand kicks in
    // one place. Two-way: adds what the DB wants, removes what it
    // does not. See services/peer_reconciler.rs and CHILD_PEERS.md.
    // =========================================================
    if !dev
        && matches!(
            config.mode,
            config::OperationMode::Controller | config::OperationMode::Hybrid
        )
    {
        let mode = DenyMode::parse(&config.vpn_deny_mode).unwrap_or_else(|| {
            warn!(
                "VPN_DENY_MODE={:?} is not drop|audit, using drop",
                config.vpn_deny_mode
            );
            DenyMode::Drop
        });
        let reconciler = PeerReconciler::new(
            db_pool.clone(),
            &wg_interface,
            mode,
            config.wg_keep_stray_peers,
        );
        peer_reconciler::install_global(Arc::clone(&reconciler));
        reconciler.start(300);
    }

    let app_state = AppState::new(config.clone(), peer_cache);

    // Nodes that run workloads: probe the quota backend and put every known
    // volume back under its limit (no-op where nothing changed).
    if config.mode.is_agent() {
        let cm = Arc::clone(&app_state.container_manager);
        tokio::spawn(async move { cm.reconcile_volume_quotas().await });
    }

    // Initialize clients
    let pfsense_client = init_pfsense_client();
    let haproxy_client = init_haproxy_client(&config);
    let (expose_config, expose_backend) = init_expose(&config, &pfsense_client);
    let macvlan_manager = Arc::new(MacvlanManager::with_defaults());

    // Initialize NATS
    let nats_service = if config.nats_enabled {
        match NatsService::new(
            &config.nats_url,
            config.node_id.clone(),
            matches!(
                config.mode,
                config::OperationMode::Controller | config::OperationMode::Hybrid
            ),
        )
        .await
        {
            Ok(service) => {
                info!("✅ NATS service initialized");
                Some(Arc::new(service))
            }
            Err(e) => {
                error!("❌ Failed to initialize NATS: {}", e);
                None
            }
        }
    } else {
        info!("📡 NATS disabled");
        None
    };

    // =========================================================
    // ROUTE RECONCILER - re-provisions missing routes from DB
    // Catches routes lost to systemd-networkd restarts, netplan
    // apply, unattended-upgrades, etc. Runs every 5 minutes.
    // =========================================================
    if !dev
        && matches!(
            config.mode,
            config::OperationMode::Controller | config::OperationMode::Hybrid
        )
    {
        let route_reconciler =
            RouteReconciler::new(Arc::clone(&app_state.route_manager), db_pool.clone());
        route_reconciler.start().await;
    }

    // Create orchestrator
    let orchestrator = OrchestratorService::new(
        &config,
        nats_service.clone(),
        Arc::clone(&app_state.container_manager),
    );

    // Start background tasks
    orchestrator.run_background_tasks().await;

    // Controller-specific setup
    if let Some(nats) = &nats_service {
        if nats.is_controller() {
            nats.start_cluster_state_broadcast(
                config.cluster_state_broadcast_interval,
                Arc::clone(&orchestrator.nodes),
            )
            .await;

            // Sync routes from database using managed pool
            {
                match storage::sync_routes_on_startup(&app_state.route_manager, &db_pool).await {
                    Ok(storage::SyncReport {
                        added,
                        skipped,
                        failed,
                        stale_removed,
                    }) => {
                        info!(
                                "Routes synced: {added} added, {skipped} skipped, {failed} failed, {stale_removed} stale removed"
                            )
                    }
                    Err(e) => error!("Failed to sync routes: {}", e),
                }
            }
        }
    }

    // =========================================================
    // EVENT STORE — deploy lifecycle events in PostgreSQL
    // Controller subscribes to NATS deploy events and writes
    // them to the deploy_events table. CLI reads via GET /api/events.
    // =========================================================
    let event_store = Arc::new(EventStore::new(db_pool.clone()));

    if let Some(nats) = &nats_service {
        if nats.is_controller() {
            start_event_collector(nats.get_client().clone(), Arc::clone(&event_store)).await;
        }
    }

    // =========================================================
    // ENERGY — watts and CO₂ per container (services/energy)
    // Controller: join meter readings with the agents' CPU samples,
    // poll Energinet for grid intensity, roll minute rows up hourly.
    // =========================================================
    let mut energy_collector: Option<std::sync::Arc<services::energy::collector::EnergyCollector>> =
        None;
    if config.energy_enabled {
        if let Some(nats) = &nats_service {
            if nats.is_controller() {
                let collector = services::energy::collector::EnergyCollector::new(db_pool.clone());
                std::sync::Arc::clone(&collector)
                    .start(nats.get_client().clone())
                    .await;
                energy_collector = Some(collector);
                services::energy::energinet::EnerginetPoller::new(
                    db_pool.clone(),
                    config.energinet_api_url.clone(),
                    config.energy_price_area.clone(),
                )
                .spawn(std::time::Duration::from_secs(300));
                services::energy::rollup::spawn(
                    db_pool.clone(),
                    std::time::Duration::from_secs(600),
                );
            }
        }
    }

    // =========================================================
    // MONITORING — node and container telemetry, state changes, alarms
    // (services/monitoring, setup/MONITORING.md). Controller: ingest the
    // agents' samples and heartbeat snapshots, roll up hourly. The alarm
    // evaluator starts below, once the owner notify client exists.
    // =========================================================
    let mut monitoring_ingest: Option<Arc<services::monitoring::ingest::Ingest>> = None;
    if config.monitoring_enabled {
        if let Some(nats) = &nats_service {
            if nats.is_controller() {
                let ingest = services::monitoring::ingest::Ingest::install(db_pool.clone()).await;
                Arc::clone(&ingest).start(nats.get_client().clone()).await;
                services::monitoring::spawn_rollup(
                    db_pool.clone(),
                    std::time::Duration::from_secs(600),
                );
                monitoring_ingest = Some(ingest);
            }
        }
    }

    // =========================================================
    // CUSTOM DOMAINS (BYO domain) — controller/hybrid only
    // 1. Spawn the dedicated ACME challenge listener (second socket in
    //    THIS process — one binary, two binds; the main API stays
    //    WireGuard-only).
    // 2. Bootstrap the shared ACME challenge routing on HAProxy
    //    (idempotent; safe on every boot).
    // 3. Spawn the domain reconciler state machine.
    // =========================================================
    let custom_domains = init_custom_domains(&config);

    if custom_domains.routes_config.enabled
        && matches!(
            config.mode,
            config::OperationMode::Controller | config::OperationMode::Hybrid
        )
    {
        // Dedicated challenge listener: exposes exactly ONE route
        // (GET /.well-known/acme-challenge/<token>) on the LAN side,
        // sharing the in-memory ChallengeStore with the ACME manager.
        match parse_challenge_addr(&custom_domains.challenge_addr) {
            Ok((ip, port)) => {
                let figment = rocket::Config::figment()
                    .merge(("address", ip))
                    .merge(("port", port));
                let challenge_rocket = rocket::custom(figment)
                    .manage(custom_domains.challenge_store.clone())
                    .mount("/", routes![routes::domains::acme_challenge]);
                let addr = custom_domains.challenge_addr.clone();
                tokio::spawn(async move {
                    if let Err(e) = challenge_rocket.launch().await {
                        error!(
                            "❌ ACME challenge listener on {} failed: {} — custom-domain certificate issuance will NOT work until this is fixed",
                            addr, e
                        );
                    }
                });
                info!(
                    "🔏 ACME challenge listener bound on {} (single route, LAN-facing)",
                    custom_domains.challenge_addr
                );
            }
            Err(e) => {
                error!(
                    "❌ Invalid CUSTOM_DOMAINS_CHALLENGE_ADDR '{}': {} — challenge listener NOT started",
                    custom_domains.challenge_addr, e
                );
            }
        }

        match haproxy_client
            .ensure_acme_challenge_route(&custom_domains.challenge_addr)
            .await
        {
            Ok(_) => info!("✅ ACME challenge routing bootstrapped"),
            Err(e) => {
                // Don't crash the API — domains simply stay pending until
                // the reconciler's next activation attempt or a restart.
                error!(
                    "❌ ACME challenge bootstrap failed (custom domains will not activate until this is fixed): {}",
                    e
                );
            }
        }

        if let Some(acme_manager) = &custom_domains.acme_manager {
            let reconciler = Arc::new(services::domain_reconciler::DomainReconciler::new(
                db_pool.clone(),
                Arc::clone(&haproxy_client),
                Arc::clone(&pfsense_client),
                Arc::clone(&custom_domains.dns_verifier),
                Arc::clone(acme_manager),
                custom_domains.reconciler_settings.clone(),
            ));
            reconciler.start();
        }
    }

    // =========================================================
    // PUBLIC TCP PORTS (expose) — controller/hybrid only
    // The exposures table is the desired state; this keeps the edge
    // equal to it (expiry, stopped containers, moved addresses, a
    // restored firewall, orphaned objects). See services/expose_reconciler.rs.
    // =========================================================
    if expose_config.enabled
        && matches!(
            config.mode,
            config::OperationMode::Controller | config::OperationMode::Hybrid
        )
    {
        Arc::new(services::expose_reconciler::ExposeReconciler::new(
            db_pool.clone(),
            Arc::clone(&expose_backend),
            Arc::clone(&pfsense_client),
            expose_config.clone(),
        ))
        .start();
    }

    // =========================================================
    // AGENT-SPECIFIC SETUP - CRITICAL FOR REBOOT SURVIVAL
    // =========================================================

    if dev || config.network_mode.is_bridge() {
        // Bridge networking: no VPN return routes, no shims, no macvlan.
        info!("🌉 Bridge networking — skipping VPN routes and macvlan setup");
    } else {
        // Setup VPN return routes (so containers can reply to VPN clients)
        if let Err(e) = ensure_agent_vpn_routes(&config).await {
            error!("❌ CRITICAL: Failed to setup agent VPN routes: {}", e);
            panic!("Agent cannot start without return routes - security requirement");
        }

        // =========================================================
        // AGENT ROUTE RECONCILER - VPN return route + tenant routes
        // =========================================================
        if matches!(
            config.mode,
            config::OperationMode::Agent | config::OperationMode::Hybrid
        ) {
            let agent_reconciler = services::route_manager::AgentRouteReconciler::new(
                &config.vpn_network,
                &config.controller_internal_ip,
                &config.agent_interface,
            );
            agent_reconciler.start().await;
        }

        // Backup snapshots left behind by a crash mid-export
        services::volume_backup::sweep_stale_snapshots().await;

        if config.network_mode.is_routed() {
            // Routed networking: no shims, no macvlan. The node is a router
            // for its sandboxes, so it must forward; each sandbox's /32 route
            // comes and goes with its link.
            if config.mode.is_agent() {
                match services::routed_network::ensure_ip_forward().await {
                    Ok(true) => warn!(
                        "⚠️ net.ipv4.ip_forward was off; switched on. Persist it in /etc/sysctl.d \
                         (install-node.sh --network routed does)"
                    ),
                    Ok(false) => {}
                    Err(e) => {
                        error!("❌ CRITICAL: cannot enable IPv4 forwarding: {}", e);
                        panic!("A routed node cannot reach its sandboxes without forwarding");
                    }
                }
                info!("🛣️ Routed networking: one link and one /32 route per sandbox");

                if matches!(config.mode, config::OperationMode::Agent) {
                    let ruleset = Arc::new(services::worker_ruleset::WorkerRuleset::new(
                        &config.agent_interface,
                        &config.vpn_network,
                        config.egress_address.as_deref(),
                    ));
                    if let Err(e) = services::worker_ruleset::start(ruleset).await {
                        error!("❌ CRITICAL: worker ruleset not applied: {}", e);
                        panic!("A routed worker without its ruleset forwards everything");
                    }
                } else {
                    // A hybrid node already has the controller's forward chain
                    // (policy drop), which knows nothing of sandbox-initiated
                    // traffic.
                    warn!(
                        "⚠️ NETWORK_MODE=routed on a hybrid node: sandboxes can be reached, \
                         but nothing they start themselves is forwarded. \
                         Run the controller and the worker on separate servers."
                    );
                }
            }
        } else {
            // Setup macvlan shim + routes (so containers are reachable)
            // This is idempotent - safe to run every boot
            if let Err(e) = ensure_agent_macvlan_setup(&macvlan_manager, &config).await {
                error!("❌ WARNING: Macvlan setup failed: {}", e);
                // Don't panic - containers may still work if setup was manual
            }
        }
    }

    // Energy: CPU time per container, published for the controller to
    // attribute meter readings with. Any node that runs containers.
    if config.energy_enabled && config.mode.is_agent() {
        if let Some(nats) = &nats_service {
            services::energy::cpu_sampler::CpuSampler {
                exec: Arc::clone(&app_state.exec),
                nats: nats.get_client().clone(),
                node_id: config.node_id.clone(),
                interval: std::time::Duration::from_secs(config.energy_sample_interval_seconds),
            }
            .spawn();
        }
    }

    // Monitoring: container state snapshot for the heartbeat and one
    // telemetry sample per minute. Any node that runs containers.
    if config.monitoring_enabled && config.mode.is_agent() {
        if let Some(nats) = &nats_service {
            services::monitoring::sampler::Sampler {
                exec: Arc::clone(&app_state.exec),
                nats: nats.get_client().clone(),
                node_id: config.node_id.clone(),
                interval: std::time::Duration::from_secs(config.monitoring_sample_interval_seconds),
            }
            .spawn();
        }
    }

    // Lifecycle reaper — any node that runs containers (agent / hybrid / dev)
    if config.mode.is_agent() {
        let pool_for_reaper = if matches!(config.mode, config::OperationMode::Hybrid) {
            Some(db_pool.clone())
        } else {
            None
        };
        Arc::new(services::reaper::Reaper {
            runtime_binary: config.container_runtime.clone(),
            container_manager: Arc::clone(&app_state.container_manager),
            exec: Arc::clone(&app_state.exec),
            nats: nats_service.clone(),
            pool: pool_for_reaper,
            node_id: config.node_id.clone(),
            interval: std::time::Duration::from_secs(30),
        })
        .spawn();
    }

    // Customer mail goes through the signup backend; the deletion runner
    // purges due requests (controller/hybrid only, see ACCOUNT_LIFECYCLE.md).
    let mail_client =
        services::mail_client::MailClient::new(&config.signup_api_url, &config.admin_api_key);
    let mut deletion_runner = services::account_deletion::Runner(None);
    if matches!(
        config.mode,
        config::OperationMode::Controller | config::OperationMode::Hybrid
    ) {
        // One push when pfSense/HAProxy calls have failed for a quarter of an
        // hour, one when they work again (see services/edge_health.rs).
        services::edge_health::spawn_watchdog(Arc::clone(&pfsense_client), mail_client.clone());
        // Monitoring alarms: one push when a condition opens, one when it
        // closes (services/monitoring/alarms.rs).
        if let Some(ingest) = &monitoring_ingest {
            services::monitoring::alarms::spawn(
                db_pool.clone(),
                Arc::clone(ingest),
                mail_client.clone(),
                std::time::Duration::from_secs(60),
                config.monitoring_alerts,
            );
        }
        let deps = Arc::new(services::account_deletion::PurgeDeps {
            pool: db_pool.clone(),
            haproxy: Arc::clone(&haproxy_client),
            pfsense: Arc::clone(&pfsense_client),
            expose: Arc::clone(&expose_backend),
            nats: nats_service.clone(),
            container_manager: Arc::clone(&app_state.container_manager),
            route_manager: Arc::clone(&app_state.route_manager),
            local_node: matches!(config.mode, config::OperationMode::Hybrid)
                .then(|| config.node_id.clone()),
            mail: mail_client.clone(),
        });
        deletion_runner = services::account_deletion::Runner(Some(Arc::clone(&deps)));
        services::account_deletion::spawn_runner(
            deps,
            config.account_deletion_auto_purge,
            std::time::Duration::from_secs(config.account_deletion_interval_seconds.max(30)),
        );
        info!(
            "🧹 Account deletion runner: grace {} day(s), auto purge {}",
            config.account_deletion_grace_days,
            if config.account_deletion_auto_purge {
                "ON"
            } else {
                "off (admin purge finishes due deletions)"
            }
        );
    }

    // Log startup info
    log_startup_info(&config, nats_service.is_some());

    // Build Rocket
    let rocket_config = rocket::Config::figment()
        .merge(("address", config.bind_address.clone()))
        .merge(("port", config.bind_port));

    let rocket = rocket::custom(rocket_config)
        .manage(app_state)
        .manage(orchestrator)
        .manage(pfsense_client)
        .manage(haproxy_client)
        .manage(macvlan_manager)
        .manage(event_store)
        .manage(db_pool)
        .manage(mail_client)
        .manage(deletion_runner)
        .manage(expose_config)
        .manage(expose_backend)
        .manage(custom_domains.routes_config)
        .manage(custom_domains.challenge_store)
        .manage(custom_domains.dns_verifier)
        .manage(routes::nodes::EnergyLiveness(energy_collector))
        .manage(routes::energy::EnergyPriceArea(
            config.energy_price_area.clone(),
        ));

    // Mount routes based on mode
    match config.mode {
        config::OperationMode::Agent => {
            // Agent: no database, minimal routes
            rocket.mount(
                "/api",
                routes![
                    routes::status::get_status,
                    routes::health::health,
                    routes::nodes::list_nodes,
                    // exec/shell/wait: the controller relays user requests here
                    routes::stream::internal_stream,
                    routes::stream::internal_wait,
                    // volume backup/restore: relayed the same way
                    routes::volumes::internal_export,
                    routes::volumes::internal_import,
                ],
            )
        }
        _ => {
            // Controller/Hybrid: full functionality
            rocket.mount(
                "/api",
                routes![
                    // Container operations
                    routes::containers::deploy_container,
                    routes::containers::list_containers_route,
                    routes::containers::delete_container,
                    routes::containers::start_container,
                    routes::containers::stop_container,
                    routes::containers::get_container_logs,
                    routes::containers::inspect_container,
                    routes::containers::get_container_config_route,
                    routes::containers::upgrade_container,
                    // exec / shell (kubectl model; hybrid serves local, else relays)
                    routes::stream::container_stream,
                    routes::stream::container_exec,
                    routes::stream::container_wait,
                    routes::stream::internal_stream,
                    routes::stream::internal_wait,
                    // volume backup / restore (hybrid serves local, else relays)
                    routes::volumes::backup_volume,
                    routes::volumes::restore_volume,
                    routes::volumes::internal_export,
                    routes::volumes::internal_import,
                    // Node operations
                    routes::nodes::list_nodes,
                    routes::nodes::my_nodes,
                    routes::nodes::register_node,
                    // Status & auth
                    routes::status::get_status,
                    routes::health::health,
                    routes::status::verify_auth,
                    routes::status::get_network_info,
                    // Own account: status, deletion with emailed code, restore
                    routes::account::get_account,
                    routes::account::request_deletion,
                    routes::account::confirm_deletion,
                    routes::account::cancel_deletion,
                    // IPv6 firewall management
                    routes::ipv6::open_ipv6_firewall,
                    routes::ipv6::close_ipv6_firewall,
                    routes::ipv6::get_ipv6_status,
                    routes::ipv6::list_ipv6_allocations,
                    routes::ipv6::update_ipv6_ports,
                    // Ingress routes (HAProxy + ACME)
                    routes::ingress::enable_ingress,
                    routes::ingress::disable_ingress,
                    routes::ingress::get_ingress_status,
                    routes::ingress::list_ingress,
                    // Custom domains (BYO domain)
                    // Public TCP ports (expose)
                    routes::expose::create_exposure,
                    routes::expose::list_exposures,
                    routes::expose::container_exposures,
                    routes::expose::update_exposure,
                    routes::expose::remove_exposure,
                    routes::domains::add_domain,
                    routes::domains::domain_status,
                    routes::domains::verify_domain_now,
                    routes::domains::list_domains,
                    routes::domains::remove_domain,
                    // Child WireGuard peers (CHILD_PEERS.md)
                    routes::peers::create_peer,
                    routes::peers::list_peers,
                    routes::peers::get_peer,
                    routes::peers::patch_peer,
                    routes::peers::enable_peer,
                    routes::peers::disable_peer,
                    routes::peers::rotate_peer,
                    routes::peers::delete_peer,
                    // Admin endpoints (signup-api → container-api provisioning)
                    admin_provision_tenant,
                    admin_deprovision_tenant,
                    admin_purge_tenant,
                    admin_tenants_status,
                    admin_tenants_ruleset,
                    routes::containers::admin_redeploy_container,
                    // usage
                    routes::containers::get_usage,
                    // Energy: watts and CO₂ per container
                    routes::energy::account_energy,
                    routes::energy::container_energy,
                    // Deploy lifecycle events
                    routes::events::get_events,
                ],
            )
            // NOTE: the ACME challenge route is deliberately NOT mounted on
            // this (WireGuard-only) listener — it lives on the dedicated
            // LAN-facing listener spawned earlier, keeping this listener's
            // surface to authenticated endpoints exactly.
        }
    }
}

fn log_startup_info(config: &AppConfig, nats_connected: bool) {
    match config.mode {
        config::OperationMode::Controller => info!("🎛️ Starting in CONTROLLER mode"),
        config::OperationMode::Agent => info!("🤖 Starting in AGENT mode"),
        config::OperationMode::Hybrid => info!("🔄 Starting in HYBRID mode"),
    }

    if config.nats_enabled {
        if nats_connected {
            info!("✅ NATS connected: {}", config.nats_url);
        } else {
            warn!("⚠️ NATS connection failed");
        }
    }

    // Log ingress status
    let ingress_enabled = std::env::var("INGRESS_ENABLED")
        .map(|v| v == "true")
        .unwrap_or(false);
    if ingress_enabled {
        let base_domain =
            std::env::var("INGRESS_BASE_DOMAIN").unwrap_or_else(|_| "localhost.local".to_string());
        let public_ip =
            std::env::var("INGRESS_PUBLIC_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
        info!("🚪 Ingress enabled: *.{} → {}", base_domain, public_ip);
    }

    if config.dev_mode {
        warn!("🚨 DEV MODE ENABLED 🚨");
        warn!("- Every caller is the dev user — anyone who can reach the port is trusted");
        warn!("- No WireGuard, no NATS, no Kata, bridge networking with published ports");
        warn!(
            "- API: http://{}:{}/api",
            config.bind_address, config.bind_port
        );
        warn!(
            "- Point the CLI here: nordkraft config set-api http://{}:{}/api",
            config.bind_address, config.bind_port
        );
    } else {
        info!("🔒 Production mode");
        info!("🔑 Embedded peer resolver active (no separate auth-api needed)");
    }

    info!("🔐 Admin API: allowed IPs = {:?}", config.admin_allowed_ips);
    info!(
        "🔄 Peer reconciler: DB → wg set + generated nft ruleset (deny mode {})",
        config.vpn_deny_mode
    );
}
