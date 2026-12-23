//! Fleet check-in: the phone registers with fleet-hq and sends a heartbeat, the same way the
//! servers' fleet-worker does (POST /v1/register once, then POST /v1/heartbeat), so it shows in
//! fleet-hq's `/v1/presence` with how to reach it right now: Wi-Fi address, the Wireless debugging
//! (adb) port when it is on, the app's port, the Nexus address and the app version. Agents read
//! that instead of scanning the phone's ports (operator, 2026-12-15; Tailscale is retired).
//!
//! fleet-hq is reached over the Nexus mesh: the HQ peer's tunnel IP and port (`home.rs`), which its
//! sidecar exposes. Knobs in `<config>/fleet_checkin.json`, all optional:
//!   {"on": true, "hq_peer": "home-server", "hq_port": 17700, "every_secs": 60}
//! The node id is kept in `<config>/fleet_node.json`. Nothing private is sent: addresses, ports,
//! versions and the device name only.

use serde_json::{json, Value};
use std::path::Path;

use crate::AppState;

const CONF: &str = "fleet_checkin.json";
const NODE: &str = "fleet_node.json";

#[derive(Debug, Clone)]
pub struct Knobs {
    pub on: bool,
    pub hq_peer: String,
    pub hq_port: u16,
    pub every_secs: u64,
}

pub fn knobs(dir: &Path) -> Knobs {
    let v: Value = std::fs::read_to_string(dir.join(CONF)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    Knobs {
        on: v["on"].as_bool().unwrap_or(true),
        hq_peer: v["hq_peer"].as_str().unwrap_or(&crate::home::HOME.hq.0).to_string(),
        hq_port: v["hq_port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(crate::home::HOME.hq.1),
        every_secs: v["every_secs"].as_u64().unwrap_or(60).clamp(15, 3600),
    }
}

/// The fleet node id: made once, kept for good (a new id would show as a second phone).
pub fn node_id(dir: &Path) -> (String, i64) {
    let p = dir.join(NODE);
    if let Some(v) = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        if let (Some(id), Some(at)) = (v["node_id"].as_str(), v["enrolled_at"].as_i64()) {
            if uuid::Uuid::parse_str(id).is_ok() {
                return (id.to_string(), at);
            }
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    let at = chrono::Utc::now().timestamp_millis();
    let _ = std::fs::write(&p, json!({"node_id": id, "enrolled_at": at}).to_string());
    (id, at)
}

/// What the phone tells the fleet about how to reach it. Pure, so the content is tested.
pub fn reach(lan_ip: Option<&str>, app_port: u16, device: &serde_json::Map<String, Value>, nexus_ip: Option<&str>, app_version: Option<&str>) -> Value {
    let wd = device.get("wireless_debugging").and_then(|v| v.as_bool()).unwrap_or(false);
    let adb_port = device.get("adb_port").and_then(|v| v.as_u64()).filter(|_| wd);
    json!({
        "kind": "phone",
        "lan_ip": lan_ip,
        "app": lan_ip.map(|ip| format!("{ip}:{app_port}")),
        "wireless_debugging": wd,
        "adb": match (lan_ip, adb_port) { (Some(ip), Some(p)) => json!(format!("{ip}:{p}")), _ => Value::Null },
        "adb_port_note": if wd && adb_port.is_none() { device.get("adb_port_note").cloned().unwrap_or(json!("port not read yet")) } else { Value::Null },
        "nexus_ip": nexus_ip.map(|s| s.split('/').next().unwrap_or(s).to_string()),
        "app_version": app_version,
        "reported_at_ms": chrono::Utc::now().timestamp_millis(),
    })
}

pub fn register_body(id: &str, enrolled_at: i64, seq: i64, host: &str, ip: &str, version: &str) -> Value {
    json!({
        "node_id": id, "sequence": seq, "timestamp_ms": chrono::Utc::now().timestamp_millis(),
        "identity": {"node_id": id, "hostname": host, "enrolled_at": enrolled_at, "identity_path": NODE},
        "capabilities": {
            "hostname": host, "ip": ip, "os": "android", "arch": std::env::consts::ARCH,
            "cpu_model": "", "cpu_cores": std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(0),
            "ram_total_mb": 0, "gpu_count": 0, "backends": [], "paddler_version": null,
            "worker_version": format!("nautik9 {version}"), "mac_address": "", "net_iface": "wlan0",
        },
        "state": "Online", "gpus": [], "models": [], "paddler": null,
    })
}

pub fn heartbeat_body(id: &str, seq: i64, host: &str, ip: &str, reach: Value) -> Value {
    json!({
        "node_id": id, "sequence": seq, "timestamp_ms": chrono::Utc::now().timestamp_millis(),
        "hostname": host, "ip": ip, "state": "Online",
        "gpu_summary": {"total": 0, "free": 0, "busy_forge": 0, "busy_external": 0, "reserved": 0, "unknown": 0},
        "paddler_running": false, "reach": reach,
    })
}

/// One check-in against `base` (fleet-hq's address). Registers when HQ does not know the node yet.
pub async fn check_in(client: &reqwest::Client, base: &str, id: &str, enrolled_at: i64, host: &str, ip: &str, version: &str, reach: Value) -> Result<&'static str, String> {
    // Sequence = time in ms: always higher than the last one, across app restarts too.
    let seq = chrono::Utc::now().timestamp_millis();
    let hb: Value = client.post(format!("{base}/v1/heartbeat")).json(&heartbeat_body(id, seq, host, ip, reach.clone()))
        .send().await.map_err(|e| format!("heartbeat: {e}"))?
        .json().await.map_err(|e| format!("heartbeat reply: {e}"))?;
    if hb["request_full_reconcile"].as_bool() != Some(true) {
        return Ok("heartbeat");
    }
    let r: Value = client.post(format!("{base}/v1/register")).json(&register_body(id, enrolled_at, seq + 1, host, ip, version))
        .send().await.map_err(|e| format!("register: {e}"))?
        .json().await.map_err(|e| format!("register reply: {e}"))?;
    if r["accepted"].as_bool() != Some(true) {
        return Err(format!("register refused: {}", r["message"].as_str().unwrap_or("no reason")));
    }
    // A heartbeat right after, so presence has the time and the reach.
    client.post(format!("{base}/v1/heartbeat")).json(&heartbeat_body(id, seq + 2, host, ip, reach))
        .send().await.map_err(|e| format!("heartbeat after register: {e}"))?;
    Ok("registered")
}

fn lan_ip() -> Option<String> {
    use crate::source_gate::{classify, Class};
    let all = crate::admin_api::interface_addrs();
    all.iter().find(|(n, ip)| ip.is_ipv4() && n.starts_with("wlan") && classify(*ip) == Some(Class::Lan))
        .or_else(|| all.iter().find(|(_, ip)| ip.is_ipv4() && classify(*ip) == Some(Class::Lan)))
        .map(|(_, ip)| ip.to_string())
}

/// Start the loop (once, at serve start). Prints each change of outcome, not every minute.
pub fn spawn(st: AppState, dir: std::path::PathBuf, app_port: u16) {
    tokio::spawn(async move {
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15)).build().unwrap_or_default();
        let version = std::env::var("NAUTIK9_APP_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
        let mut last = String::new();
        loop {
            let k = knobs(&dir);
            if k.on {
                let outcome = once(&st, &dir, &client, &k, app_port, &version).await;
                let line = match &outcome { Ok(s) => format!("ok ({s})"), Err(e) => format!("not sent: {e}") };
                if line != last && !(line.starts_with("ok") && last.starts_with("ok")) {
                    println!("Fleet check-in: {line}");
                }
                last = line;
            }
            tokio::time::sleep(std::time::Duration::from_secs(k.every_secs)).await;
        }
    });
}

async fn once(st: &AppState, dir: &Path, client: &reqwest::Client, k: &Knobs, app_port: u16, version: &str) -> Result<&'static str, String> {
    let (peer, port) = (k.hq_peer.clone(), k.hq_port);
    let (base, me) = tokio::task::spawn_blocking(move || crate::nexus_api::mesh_base(&peer, port))
        .await.map_err(|e| e.to_string())??;
    let (id, enrolled_at) = node_id(dir);
    let lan = lan_ip();
    let device = st.admin.debug.lock().map(|d| d.device.clone()).unwrap_or_default();
    let host = me.device_name.clone().unwrap_or_else(|| "nautik9-phone".into());
    let ip = lan.clone().or_else(|| me.tunnel_ip.clone()).unwrap_or_default();
    let r = reach(lan.as_deref(), app_port, &device, me.tunnel_ip.as_deref(), Some(version));
    check_in(client, &base, &id, enrolled_at, &host, &ip, version, r).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    #[test]
    fn reach_names_the_adb_address_only_while_debugging_is_on() {
        let mut d = serde_json::Map::new();
        d.insert("wireless_debugging".into(), json!(true));
        d.insert("adb_port".into(), json!(41377));
        let r = reach(Some("192.0.2.36"), 8340, &d, Some("10.99.0.4/32"), Some("0.16.4 (66)"));
        assert_eq!(r["adb"], "192.0.2.36:41377");
        assert_eq!(r["app"], "192.0.2.36:8340");
        assert_eq!(r["nexus_ip"], "10.99.0.4");
        d.insert("wireless_debugging".into(), json!(false));
        let r = reach(Some("192.0.2.36"), 8340, &d, None, None);
        assert_eq!(r["adb"], Value::Null);
        assert_eq!(r["adb_port_note"], Value::Null);
    }

    #[test]
    fn node_id_is_made_once_and_kept() {
        let t = tempfile::tempdir().unwrap();
        let a = node_id(t.path());
        assert_eq!(node_id(t.path()), a);
    }

    #[test]
    fn knobs_have_defaults_and_clamp() {
        let t = tempfile::tempdir().unwrap();
        let k = knobs(t.path());
        assert!(k.on);
        assert_eq!((k.hq_peer.as_str(), k.hq_port, k.every_secs), (crate::home::HOME.hq.0.as_str(), crate::home::HOME.hq.1, 60));
        std::fs::write(t.path().join(CONF), r#"{"every_secs": 1, "on": false}"#).unwrap();
        let k = knobs(t.path());
        assert_eq!((k.on, k.every_secs), (false, 15));
    }

    /// Against a stand-in HQ that does not know the node: heartbeat, then register, then heartbeat.
    #[tokio::test]
    async fn unknown_node_registers_then_heartbeats() {
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Default::default();
        let (s1, s2) = (seen.clone(), seen.clone());
        let app = Router::new()
            .route("/v1/heartbeat", post(move |Json(b): Json<Value>| {
                let s = s1.clone();
                async move {
                    let first = s.lock().unwrap().is_empty();
                    s.lock().unwrap().push(("hb".into(), b));
                    Json(json!({"request_full_reconcile": first}))
                }
            }))
            .route("/v1/register", post(move |Json(b): Json<Value>| {
                let s = s2.clone();
                async move {
                    s.lock().unwrap().push(("reg".into(), b));
                    Json(json!({"accepted": true}))
                }
            }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let c = reqwest::Client::new();
        let reach = json!({"lan_ip": "192.0.2.36"});
        let out = check_in(&c, &base, "00000000-0000-4000-8000-000000000001", 1, "nautik9-s25ultra", "192.0.2.36", "0.16.4", reach.clone()).await.unwrap();
        assert_eq!(out, "registered");
        let v = seen.lock().unwrap().clone();
        assert_eq!(v.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["hb", "reg", "hb"]);
        assert_eq!(v[1].1["capabilities"]["os"], "android");
        assert_eq!(v[2].1["reach"], reach);
        assert!(v[2].1["sequence"].as_i64() > v[1].1["sequence"].as_i64());
        assert_eq!(check_in(&c, &base, "00000000-0000-4000-8000-000000000001", 1, "h", "i", "v", json!({})).await.unwrap(), "heartbeat");
    }
}
