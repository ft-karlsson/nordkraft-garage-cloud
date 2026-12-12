// routes/nodes.rs - Node management routes
use crate::config::OperationMode;
use crate::controller::OrchestratorService;
use crate::guards::AuthenticatedUser;
use crate::models::NodeInfo;
use crate::services::energy::collector::EnergyCollector;
use chrono::{DateTime, Duration, Utc};
use rocket::serde::json::Json;
use sqlx::Row;
use std::collections::HashMap;
use std::sync::Arc;

/// Managed state: the energy collector, when this process runs one. Its
/// per-node "last CPU sample" is the controller's one steady live signal.
pub struct EnergyLiveness(pub Option<Arc<EnergyCollector>>);

/// A heartbeat or CPU sample this recent means the node is online.
const ONLINE_WITHIN: i64 = 180;

/// The garage's nodes. The `nodes` table is the list (what is registered);
/// liveness comes from the agents: a NATS heartbeat or a CPU sample in the
/// last 3 minutes. The in-memory map alone is not enough: it empties on a
/// controller restart until the agents re-register, and a node whose agent
/// is down drops out of it, which is exactly when "offline" matters. Each
/// entry keeps the fields the CLI and TUI read (`address`, `port`,
/// `last_heartbeat`) and adds name, location, garage, price area and when
/// the node's energy meter was last read. `capacity` is the latest disk
/// report per node (volumes and rootfs filesystems, MB).
#[get("/nodes")]
pub async fn list_nodes(
    orchestrator: &rocket::State<OrchestratorService>,
    pool: &rocket::State<sqlx::PgPool>,
    liveness: &rocket::State<EnergyLiveness>,
) -> Json<serde_json::Value> {
    let in_memory: HashMap<String, NodeInfo> = orchestrator
        .get_nodes()
        .await
        .into_iter()
        .map(|n| (n.id.clone(), n))
        .collect();
    let capacity = orchestrator.capacities().await;
    let isolation = orchestrator.isolations().await;
    let (cpu_seen, meter_seen) = match &liveness.0 {
        Some(c) => (c.nodes_seen().await, c.meters_seen().await),
        None => (HashMap::new(), HashMap::new()),
    };
    let rows = sqlx::query(
        "SELECT node_id, name, location, garage_id, price_area
         FROM nodes WHERE status = 'active' ORDER BY node_id",
    )
    .fetch_all(pool.inner())
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(_) => {
            // No database (agent mode): what this process knows.
            let nodes: Vec<NodeInfo> = in_memory.into_values().collect();
            return Json(serde_json::json!({
                "nodes": nodes,
                "capacity": capacity,
                "isolation": isolation,
            }));
        }
    };
    let now = Utc::now();
    let fresh =
        |t: Option<&DateTime<Utc>>| t.is_some_and(|t| now - *t < Duration::seconds(ONLINE_WITHIN));
    // A hybrid node is the process answering this request: online by definition,
    // heartbeats or not (a dev node has no NATS to hear itself on).
    let local_node =
        matches!(orchestrator.mode, OperationMode::Hybrid).then_some(orchestrator.node_id.as_str());
    let nodes: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let id: String = r.get("node_id");
            let mem = in_memory.get(&id);
            let heartbeat = mem.map(|n| n.last_heartbeat);
            let cpu = cpu_seen.get(&id).copied();
            let last_seen = [heartbeat, cpu].into_iter().flatten().max();
            let online =
                local_node == Some(id.as_str()) || fresh(heartbeat.as_ref()) || fresh(cpu.as_ref());
            serde_json::json!({
                "id": id,
                "address": mem.map(|n| n.address.clone()).unwrap_or_default(),
                "port": mem.map(|n| n.port).unwrap_or(0),
                "status": if online { "online" } else { "offline" },
                "last_heartbeat": heartbeat,
                "last_seen": last_seen,
                "name": r.get::<Option<String>, _>("name"),
                "location": r.get::<Option<String>, _>("location"),
                "garage": r.get::<Option<String>, _>("garage_id"),
                "price_area": r.get::<Option<String>, _>("price_area"),
                "meter_seen": meter_seen.get(&id),
                "runtime": isolation.get(&id).map(|i| i.runtime.clone()),
                "network_mode": isolation.get(&id).and_then(|i| i.network_mode.clone()),
            })
        })
        .collect();
    Json(serde_json::json!({ "nodes": nodes, "capacity": capacity }))
}

/// The nodes this user's containers run on, with the hardware behind them.
/// Tenant-facing, so the selection is deliberately narrow: what the machine
/// is (type, architecture, cores, memory, storage) and where it stands. No
/// addresses, no capacity, no tags, and never a node the user has nothing on:
/// where other tenants run is not this user's to know.
#[get("/nodes/mine")]
pub async fn my_nodes(
    user: AuthenticatedUser,
    pool: &rocket::State<sqlx::PgPool>,
) -> Json<serde_json::Value> {
    let rows = sqlx::query(
        "SELECT n.node_id, n.name, n.location, n.garage_id, n.price_area,
                n.hardware_type, n.architecture, n.cpu_cores, n.memory_gb, n.storage_type,
                array_agg(c.container_name::TEXT ORDER BY c.container_name) AS containers
         FROM containers c
         JOIN nodes n ON n.node_id = c.node_id
         WHERE c.user_id = $1 AND c.status != 'deleted'
         GROUP BY n.node_id
         ORDER BY n.node_id",
    )
    .bind(&user.0.id)
    .fetch_all(pool.inner())
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            return Json(serde_json::json!({
                "error": format!("Failed to fetch nodes: {}", e)
            }));
        }
    };
    let nodes: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.get::<String, _>("node_id"),
                "name": r.get::<Option<String>, _>("name"),
                "location": r.get::<Option<String>, _>("location"),
                "garage": r.get::<Option<String>, _>("garage_id"),
                "price_area": r.get::<Option<String>, _>("price_area"),
                "hardware": {
                    "type": r.get::<Option<String>, _>("hardware_type"),
                    "architecture": r.get::<Option<String>, _>("architecture"),
                    "cpu_cores": r.get::<Option<i32>, _>("cpu_cores"),
                    "memory_gb": r.get::<Option<i32>, _>("memory_gb"),
                    "storage_type": r.get::<Option<String>, _>("storage_type"),
                },
                "containers": r.get::<Vec<String>, _>("containers"),
            })
        })
        .collect();
    Json(serde_json::json!({ "nodes": nodes }))
}

#[post("/nodes/register", data = "<node_info>")]
pub async fn register_node(
    node_info: Json<NodeInfo>,
    orchestrator: &rocket::State<OrchestratorService>,
) -> Json<serde_json::Value> {
    match orchestrator.register_node(node_info.into_inner()).await {
        Ok(_) => Json(serde_json::json!({"status": "registered"})),
        Err(e) => Json(serde_json::json!({"error": e.to_string()})),
    }
}
