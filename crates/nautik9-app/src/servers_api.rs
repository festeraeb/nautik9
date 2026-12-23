//! The Servers tab: one button per fleet machine's management controller (BMC), reached over the
//! Nexus mesh through the BMC gate on the standby machine. That path needs neither the main machine nor the website:
//! the phone's Nexus server and the gate both run on the standby machine.
//!
//!   GET  /api/servers             {machines: [{id, name, about, url?, url2?, mesh?}], probe, source, error?}
//!   GET  /api/servers/reach       {machines: [{id, ok, why?}]}: each mesh machine asked for its web page
//!   POST /api/servers/{id}/open   {ok, url}: a loopback address on this device that leads to the machine
//!
//! The list is data: `servers.json` in the config folder (`~/.config/nautik9/servers.json`), or the
//! built-in default when the file is absent or unreadable (then `error` says why). A machine has
//! `mesh` (a Nexus peer and port, opened by this server) or `url` (opened as it is; the page then
//! measures reachability itself from `probe`, plain HTTP).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::extract::Path;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::webxdc_api::Runtime;
use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/servers", get(list)).route("/api/servers/reach", get(reach)).route("/api/servers/{id}/open", post(open))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub about: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<Mesh>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Mesh {
    pub peer: String,
    pub port: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Servers {
    /// Plain-HTTP address the page times to tell whether the gate answers; empty = never probe.
    #[serde(default)]
    pub probe: String,
    pub machines: Vec<Machine>,
}

pub fn default_servers() -> Servers {
    let h = &*crate::home::HOME;
    let m = |id: &str, port| Machine { id: id.into(), name: id.into(), about: "Power on/off and remote screen".into(), url: String::new(), url2: None, mesh: Some(Mesh { peer: h.bmc_peer.clone(), port }) };
    Servers { probe: String::new(), machines: h.bmc.iter().map(|(id, port)| m(id, *port)).collect() }
}

fn http_url(u: &str) -> bool {
    u.starts_with("https://") || u.starts_with("http://")
}

/// Parse and check a config file's text. Only http(s) addresses are accepted (they are opened by
/// the phone's browser, so nothing else may be smuggled in).
pub fn parse(text: &str) -> Result<Servers, String> {
    let s: Servers = serde_json::from_str(text).map_err(|e| format!("servers.json: {e}"))?;
    if s.machines.is_empty() {
        return Err("servers.json: no machines".into());
    }
    if !s.probe.is_empty() && !http_url(&s.probe) {
        return Err("servers.json: probe must be an http(s) address".into());
    }
    for x in &s.machines {
        if x.id.is_empty() || x.name.is_empty() {
            return Err("servers.json: every machine needs an id and a name".into());
        }
        if (x.mesh.is_none() && !http_url(&x.url)) || (!x.url.is_empty() && !http_url(&x.url)) || x.url2.as_deref().is_some_and(|u| !http_url(u)) {
            return Err(format!("servers.json: {} needs http(s) addresses or a mesh route", x.name));
        }
    }
    Ok(s)
}

/// The configured list, or the default and the reason the file was not used.
pub fn load(dir: &std::path::Path) -> (Servers, &'static str, Option<String>) {
    let path = dir.join("servers.json");
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (default_servers(), "default", None),
        Err(e) => (default_servers(), "default", Some(format!("servers.json: {e}"))),
        Ok(t) => match parse(&t) {
            Ok(s) => (s, "file", None),
            Err(e) => (default_servers(), "default", Some(e)),
        },
    }
}

async fn list(Extension(rt): Extension<Runtime>) -> Response {
    let (s, source, error) = load(&rt.config_dir);
    let mut v = json!({"machines": s.machines, "probe": s.probe, "source": source});
    if let (Some(e), Some(o)) = (error, v.as_object_mut()) {
        o.insert("error".into(), Value::String(e));
    }
    (StatusCode::OK, Json(v)).into_response()
}

async fn route(m: &Mesh) -> Result<String, String> {
    let m = m.clone();
    let (base, _) = tokio::task::spawn_blocking(move || crate::nexus_api::mesh_base(&m.peer, m.port)).await.map_err(|e| e.to_string())??;
    Ok(format!("{}/", base.replacen("http:", "https:", 1)))
}

/// A page answered. The local end of a mesh route always accepts, so only a real reply counts. Any
/// certificate will do: these controllers sign their own, and nothing but "it answers" is learned.
/// Asked twice: after the app was in the background the Nexus wakes up, and that cuts the first request.
async fn answers(m: &Mesh) -> Result<(), String> {
    if ask(m).await.is_ok() {
        return Ok(());
    }
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    ask(m).await
}

async fn ask(m: &Mesh) -> Result<(), String> {
    let url = route(m).await?;
    let c = reqwest::Client::builder().danger_accept_invalid_certs(true).redirect(reqwest::redirect::Policy::none()).timeout(std::time::Duration::from_secs(8)).build().map_err(|e| e.to_string())?;
    match c.get(url).send().await {
        Ok(r) if r.status().is_server_error() => Err(format!("the gate answers, the machine does not (HTTP {})", r.status().as_u16())),
        Ok(_) => Ok(()),
        Err(_) => Err("no answer through the Nexus".into()),
    }
}

async fn reach(Extension(rt): Extension<Runtime>) -> Response {
    let ms: Vec<_> = load(&rt.config_dir).0.machines.into_iter().filter_map(|m| m.mesh.map(|r| (m.id, r))).collect();
    let v = futures_util::future::join_all(ms.iter().map(|(id, r)| async move {
        match answers(r).await {
            Ok(()) => json!({"id": id, "ok": true}),
            Err(e) => json!({"id": id, "ok": false, "why": e}),
        }
    }))
    .await;
    Json(json!({ "machines": v })).into_response()
}

async fn open(Extension(rt): Extension<Runtime>, Path(id): Path<String>) -> Response {
    let Some(m) = load(&rt.config_dir).0.machines.into_iter().find(|m| m.id == id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": format!("no machine `{id}`")}))).into_response();
    };
    let url = match &m.mesh {
        Some(r) => route(r).await,
        None => Ok(m.url),
    };
    match url {
        Ok(url) => {
            crate::nexus_api::keep_awake();
            Json(json!({"ok": true, "url": url})).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"ok": false, "error": e}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_has_every_machine_of_the_home() {
        let d = default_servers();
        let names: Vec<_> = d.machines.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, crate::home::HOME.bmc.iter().map(|b| b.0.as_str()).collect::<Vec<_>>());
        assert!(d.machines.iter().all(|x| x.url.is_empty() && x.mesh.as_ref().is_some_and(|m| m.peer == crate::home::HOME.bmc_peer)), "over the Nexus, not Tailscale");
        assert!(parse(&serde_json::to_string(&d).unwrap()).is_ok());
    }

    #[test]
    fn file_wins_and_bad_file_falls_back_with_a_reason() {
        let dir = std::env::temp_dir().join(format!("n9-servers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (s, src, e) = load(&dir);
        assert_eq!((s, src, e), (default_servers(), "default", None));
        std::fs::write(dir.join("servers.json"), r#"{"machines":[{"id":"x","name":"x9","about":"a","url":"https://1.2.3.4:5/"}]}"#).unwrap();
        let (s, src, e) = load(&dir);
        assert_eq!((s.machines.len(), s.machines[0].name.as_str(), src, e), (1, "x9", "file", None));
        assert_eq!(s.probe, "");
        std::fs::write(dir.join("servers.json"), r#"{"machines":[{"id":"x","name":"x9","about":"a","url":"javascript:alert(1)"}]}"#).unwrap();
        let (s, src, e) = load(&dir);
        assert_eq!((s, src), (default_servers(), "default"));
        assert!(e.unwrap().contains("http(s)"));
        std::fs::write(dir.join("servers.json"), "not json").unwrap();
        assert!(load(&dir).2.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
