//! Check-in to an FCU incident (the CESARops Field Command Unit's Check-in module).
//!
//! When "Follow me" (the God's Eye Track switch) is turned on, the page sends `in`; while it follows it
//! sends a `ping` at most every `interval_s`; turning it off sends `out`. Every event is queued on disk
//! here first, with the phone's own time, and sent oldest first in batches of up to 200. An event leaves
//! the queue only after the FCU answers 200, so a phone that loses signal fills in its track later.
//! Contract: cesarops-sar-command `docs/checkin-api.md`.
//!
//!   GET  /api/checkin/settings  {configured, base, incident, has_token, device_id, device_label, person,
//!                                imei_set, imei_tail, interval_s, queued, state}
//!   POST /api/checkin/settings  {link?, base?, device_label?, person?, imei?, interval_s?}
//!                                `link` is the QR text `fcu://checkin?base=..&incident=..&token=..`
//!   POST /api/checkin/redeem    {base, code}   the short code from the FCU screen; stores base, incident, token
//!   POST /api/checkin/event     {event: in|ping|out, lat?, lon?, accuracy_m?, heading?, speed?, battery?, time_ms?}
//!                                queued, then a flush is tried at once
//!   POST /api/checkin/flush     try to send the queue now
//!   POST /api/checkin/forget    drop the incident and token (the queue for it too)
//!
//! The token is write-only (`checkin.token`, mode 600) and never returned. The IMEI is text the user
//! typed (Android does not let apps read it); only its last four digits are returned to the page.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::webxdc_api::Runtime;
use crate::AppState;

const SETTINGS: &str = "checkin.json";
const TOKEN: &str = "checkin.token";
const QUEUE: &str = "checkin-queue.jsonl";
const STATE: &str = "checkin-state.json";
const BATCH: usize = 200;
/// Pings beyond this many waiting are refused (in/out are always kept): about a week at 30 s.
const QUEUE_CAP: usize = 20_000;

/// One lock for every queue read/write, so an append never lands in the middle of a flush.
static QLOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/checkin/settings", get(settings_get).post(settings_set))
        .route("/api/checkin/redeem", post(redeem))
        .route("/api/checkin/event", post(event))
        .route("/api/checkin/flush", post(flush_now))
        .route("/api/checkin/forget", post(forget))
}

fn fail(status: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "kind": kind, "error": msg.into()}))).into_response()
}

fn read_json(p: &Path) -> Value {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}))
}

fn write_json(p: &Path, v: &Value) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, serde_json::to_string_pretty(v).unwrap_or_default())
}

fn token(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(TOKEN)).ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

/// The site root with exactly one trailing slash, http(s) only.
pub fn norm_base(b: &str) -> Option<String> {
    let b = b.trim();
    if !(b.starts_with("https://") || b.starts_with("http://")) || b.len() > 200 || b.contains(char::is_whitespace) {
        return None;
    }
    Some(format!("{}/", b.trim_end_matches('/')))
}

fn clean(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect::<String>().trim().to_string()
}

/// Settings with a device id made once and kept.
fn load(dir: &Path) -> Value {
    let mut v = read_json(&dir.join(SETTINGS));
    if v["device_id"].as_str().map_or(true, |s| s.is_empty()) {
        let id = format!("nk9-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        v["device_id"] = json!(id);
        let _ = write_json(&dir.join(SETTINGS), &v);
    }
    v
}

fn interval(v: &Value) -> u64 {
    v["interval_s"].as_u64().filter(|s| (10..=600).contains(s)).unwrap_or(30)
}

/// Parse the QR text `fcu://checkin?base=..&incident=..&token=..`.
pub fn parse_link(link: &str) -> Option<(String, String, String)> {
    let u = url::Url::parse(link.trim()).ok()?;
    if u.scheme() != "fcu" {
        return None;
    }
    let q = |k: &str| u.query_pairs().find(|(a, _)| a == k).map(|(_, b)| b.to_string()).filter(|s| !s.is_empty());
    Some((norm_base(&q("base")?)?, q("incident")?, q("token")?))
}

fn queue_lines(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(QUEUE)).map(|t| t.lines().filter(|l| !l.trim().is_empty()).map(String::from).collect()).unwrap_or_default()
}

fn write_queue(dir: &Path, lines: &[String]) -> std::io::Result<()> {
    let p = dir.join(QUEUE);
    if lines.is_empty() {
        return std::fs::remove_file(&p).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) });
    }
    let mut t = lines.join("\n");
    t.push('\n');
    crate::buzz_api::write_private_pub(&p, &t)
}

fn set_state(dir: &Path, f: impl FnOnce(&mut Value)) {
    let mut s = read_json(&dir.join(STATE));
    f(&mut s);
    let _ = write_json(&dir.join(STATE), &s);
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn settings_get(Extension(rt): Extension<Runtime>) -> Json<Value> {
    let dir = &rt.config_dir;
    let v = load(dir);
    let imei = v["imei"].as_str().unwrap_or("");
    let tail: String = imei.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    let queued = { let _g = QLOCK.lock().await; queue_lines(dir).len() };
    let has_token = token(dir).is_some();
    Json(json!({"configured": has_token && v["base"].is_string() && v["incident"].is_string(),
                "base": v["base"], "default_base": crate::home::HOME.checkin_base, "incident": v["incident"], "has_token": has_token, "device_id": v["device_id"],
                "device_label": v["device_label"].as_str().unwrap_or(""), "person": v["person"].as_str().unwrap_or(""),
                "imei_set": !imei.is_empty(), "imei_tail": tail, "interval_s": interval(&v), "queued": queued,
                "state": read_json(&dir.join(STATE))}))
}

fn store_enrolment(dir: &Path, base: &str, incident: &str, tok: &str) -> Result<(), Response> {
    let incident = clean(incident, 120);
    if incident.is_empty() || tok.trim().len() < 8 || tok.contains(char::is_whitespace) {
        return Err(fail(StatusCode::BAD_REQUEST, "bad_request", "that check-in link or code did not carry an incident and token"));
    }
    let mut v = load(dir);
    let changed = v["incident"].as_str() != Some(incident.as_str()) || v["base"].as_str() != Some(base);
    v["base"] = json!(base);
    v["incident"] = json!(incident);
    write_json(&dir.join(SETTINGS), &v).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save: {e}")))?;
    crate::buzz_api::write_private_pub(&dir.join(TOKEN), tok.trim()).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save the token: {e}")))?;
    set_state(dir, |s| { s["token_refused"] = json!(false); s["last_error"] = Value::Null; });
    if changed {
        // Events queued for another incident would be refused by this token; they are not sent there.
        let _ = write_queue(dir, &[]);
    }
    Ok(())
}

async fn settings_set(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let dir = &rt.config_dir;
    if let Some(link) = p["link"].as_str().filter(|s| !s.trim().is_empty()) {
        let Some((base, inc, tok)) = parse_link(link) else {
            return fail(StatusCode::BAD_REQUEST, "bad_request", "that is not an FCU check-in link (it starts fcu://checkin?)");
        };
        let _g = QLOCK.lock().await;
        if let Err(r) = store_enrolment(dir, &base, &inc, &tok) {
            return r;
        }
    }
    let mut v = load(dir);
    if let Some(b) = p["base"].as_str().filter(|s| !s.trim().is_empty()) {
        let Some(b) = norm_base(b) else { return fail(StatusCode::BAD_REQUEST, "bad_request", "the site address must start with https://") };
        v["base"] = json!(b);
    }
    for (k, n) in [("device_label", 80), ("person", 80)] {
        if let Some(s) = p[k].as_str() {
            v[k] = json!(clean(s, n));
        }
    }
    if let Some(s) = p["imei"].as_str() {
        let s: String = s.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        if !s.is_empty() && !(s.len() >= 14 && s.len() <= 17 && s.chars().all(|c| c.is_ascii_digit())) {
            return fail(StatusCode::BAD_REQUEST, "bad_request", "an IMEI is 15 digits (dial *#06# to see it)");
        }
        v["imei"] = json!(s);
    }
    if let Some(n) = p["interval_s"].as_u64() {
        if !(10..=600).contains(&n) {
            return fail(StatusCode::BAD_REQUEST, "bad_request", "the ping interval is 10 to 600 seconds");
        }
        v["interval_s"] = json!(n);
    }
    if let Err(e) = write_json(&dir.join(SETTINGS), &v) {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save: {e}"));
    }
    Json(json!({"ok": true})).into_response()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(12)).connect_timeout(Duration::from_secs(5)).build().unwrap_or_default()
}

async fn redeem(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let dir = &rt.config_dir;
    let base = p["base"].as_str().filter(|s| !s.trim().is_empty()).map(String::from).or_else(|| load(dir)["base"].as_str().map(String::from));
    let Some(base) = base.as_deref().and_then(norm_base) else {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "enter the FCU site address first (for example https://example.org/team/)");
    };
    let code: String = p["code"].as_str().unwrap_or("").trim().to_uppercase().chars().filter(|c| !c.is_whitespace()).collect();
    if code.len() < 4 || code.len() > 20 {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "type the short code from the FCU screen, like ABCD-2345");
    }
    if let Some((kind, msg)) = crate::buzz_api::precheck(&base).await {
        return fail(StatusCode::SERVICE_UNAVAILABLE, kind, msg);
    }
    let r = match client().post(format!("{base}api/checkin/redeem")).json(&json!({"code": code})).send().await {
        Ok(r) => r,
        Err(_) => return fail(StatusCode::BAD_GATEWAY, "unreachable", "no answer from the FCU site"),
    };
    match r.status().as_u16() {
        200 => {
            let j: Value = r.json().await.unwrap_or(Value::Null);
            let (Some(inc), Some(tok)) = (j["incident"].as_str(), j["token"].as_str()) else {
                return fail(StatusCode::BAD_GATEWAY, "refused", "the FCU answered without an incident or token");
            };
            let b = j["base"].as_str().and_then(norm_base).unwrap_or(base);
            let _g = QLOCK.lock().await;
            match store_enrolment(dir, &b, inc, tok) {
                Ok(()) => Json(json!({"ok": true, "incident": inc})).into_response(),
                Err(r) => r,
            }
        }
        404 => fail(StatusCode::NOT_FOUND, "bad_code", "that code is not valid any more (codes work once, for 15 minutes); ask for a new one"),
        429 => fail(StatusCode::TOO_MANY_REQUESTS, "slow_down", "too many tries; wait a minute"),
        s => fail(StatusCode::BAD_GATEWAY, "refused", format!("the FCU answered HTTP {s}")),
    }
}

/// Build the event the FCU expects from what the page sends; `Err` is a message for the page.
pub fn make_event(p: &Value, settings: &Value) -> Result<Value, String> {
    let ev = p["event"].as_str().unwrap_or("");
    if !matches!(ev, "in" | "ping" | "out") {
        return Err("event must be in, ping or out".into());
    }
    let (lat, lon) = (p["lat"].as_f64(), p["lon"].as_f64());
    if lat.is_some() != lon.is_some() {
        return Err("send both lat and lon, or neither".into());
    }
    if let (Some(a), Some(o)) = (lat, lon) {
        if !(-90.0..=90.0).contains(&a) || !(-180.0..=180.0).contains(&o) {
            return Err("position out of range".into());
        }
    }
    if ev == "ping" && lat.is_none() {
        return Err("a ping needs a position".into());
    }
    let ts = p["time_ms"].as_i64().and_then(chrono::DateTime::from_timestamp_millis).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)).unwrap_or_else(now_iso);
    let mut e = json!({"event": ev, "device_id": settings["device_id"], "ts": ts});
    if let Some(inc) = settings["incident"].as_str() {
        e["incident_id"] = json!(inc);
    }
    for (k, src) in [("device_label", "device_label"), ("person", "person"), ("imei", "imei")] {
        if let Some(s) = settings[src].as_str().filter(|s| !s.is_empty()) {
            e[k] = json!(s);
        }
    }
    if let (Some(a), Some(o)) = (lat, lon) {
        e["lat"] = json!(a);
        e["lon"] = json!(o);
    }
    if let Some(x) = p["accuracy_m"].as_f64().filter(|x| x.is_finite() && *x >= 0.0) {
        e["accuracy_m"] = json!(x);
    }
    if let Some(x) = p["heading"].as_f64().filter(|x| x.is_finite()) {
        e["heading"] = json!(x.rem_euclid(360.0));
    }
    if let Some(x) = p["speed"].as_f64().filter(|x| x.is_finite() && *x >= 0.0) {
        e["speed"] = json!(x);
    }
    if let Some(x) = p["battery"].as_f64().filter(|x| (0.0..=100.0).contains(x)) {
        e["battery"] = json!(x.round() as i64);
    }
    Ok(e)
}

async fn event(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let dir = rt.config_dir.clone();
    let s = load(&dir);
    if token(&dir).is_none() || !s["incident"].is_string() || !s["base"].is_string() {
        return fail(StatusCode::CONFLICT, "not_set_up", "check-in is not set up: scan or type the code from the FCU first");
    }
    let e = match make_event(&p, &s) {
        Ok(e) => e,
        Err(m) => return fail(StatusCode::BAD_REQUEST, "bad_request", m),
    };
    {
        let _g = QLOCK.lock().await;
        let mut q = queue_lines(&dir);
        if q.len() >= QUEUE_CAP && e["event"] == "ping" {
            return fail(StatusCode::INSUFFICIENT_STORAGE, "queue_full", format!("{} check-in events are waiting to be sent; pings are paused until they go", q.len()));
        }
        q.push(e.to_string());
        if let Err(err) = write_queue(&dir, &q) {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not queue the event: {err}"));
        }
    }
    let r = flush(&dir).await;
    Json(json!({"ok": true, "queued_event": e["event"], "flush": r})).into_response()
}

async fn flush_now(Extension(rt): Extension<Runtime>) -> Json<Value> {
    Json(flush(&rt.config_dir).await)
}

async fn forget(Extension(rt): Extension<Runtime>) -> Response {
    let dir = &rt.config_dir;
    let _g = QLOCK.lock().await;
    let mut v = load(dir);
    if let Some(o) = v.as_object_mut() {
        o.remove("incident");
    }
    let _ = write_json(&dir.join(SETTINGS), &v);
    let _ = std::fs::remove_file(dir.join(TOKEN));
    let _ = write_queue(dir, &[]);
    let _ = std::fs::remove_file(dir.join(STATE));
    Json(json!({"ok": true})).into_response()
}

/// Send the queue, oldest first, up to 200 at a time. Returns {sent, dropped, queued, error?, kind?}.
/// 200 removes the batch; 400 drops the one bad event the FCU names (or sends one at a time to find
/// it); 401 stops and marks the token refused; anything else keeps the queue for the next try.
pub async fn flush(dir: &Path) -> Value {
    let _g = QLOCK.lock().await;
    let s = load(dir);
    let (Some(tok), Some(base)) = (token(dir), s["base"].as_str().and_then(norm_base)) else {
        return json!({"sent": 0, "dropped": 0, "queued": queue_lines(dir).len(), "kind": "not_set_up"});
    };
    let (mut sent, mut dropped, mut size) = (0usize, 0usize, BATCH);
    let mut q = queue_lines(dir);
    let out = |q: &Vec<String>, sent: usize, dropped: usize, kind: Option<&str>, err: Option<String>| {
        let _ = write_queue(dir, q);
        set_state(dir, |st| {
            if sent > 0 {
                st["last_sent_at"] = json!(now_iso());
                st["sent_total"] = json!(st["sent_total"].as_u64().unwrap_or(0) + sent as u64);
            }
            st["last_try_at"] = json!(now_iso());
            st["last_error"] = err.clone().map_or(Value::Null, Value::from);
            if kind == Some("token_refused") {
                st["token_refused"] = json!(true);
            }
        });
        let mut r = json!({"sent": sent, "dropped": dropped, "queued": q.len()});
        if let Some(k) = kind {
            r["kind"] = json!(k);
        }
        if let Some(e) = err {
            r["error"] = json!(e);
        }
        r
    };
    if q.is_empty() {
        return json!({"sent": 0, "dropped": 0, "queued": 0});
    }
    if let Some((kind, msg)) = crate::buzz_api::precheck(&base).await {
        return out(&q, 0, 0, Some(kind), Some(msg));
    }
    let c = client();
    while !q.is_empty() {
        let n = q.len().min(size);
        let events: Vec<Value> = q[..n].iter().filter_map(|l| serde_json::from_str(l).ok()).collect();
        if events.len() != n {
            // A line that is not JSON cannot be sent; drop it and go on.
            let before = q.len();
            q.retain(|l| serde_json::from_str::<Value>(l).is_ok());
            dropped += before - q.len();
            continue;
        }
        let r = match c.post(format!("{base}api/checkin")).bearer_auth(&tok).json(&json!({"events": events})).send().await {
            Ok(r) => r,
            Err(_) => return out(&q, sent, dropped, Some("unreachable"), Some("no answer from the FCU site; events are kept and sent later".into())),
        };
        match r.status().as_u16() {
            200 => {
                q.drain(..n);
                sent += n;
            }
            400 => {
                let msg = r.json::<Value>().await.ok().and_then(|j| j["error"].as_str().map(String::from)).unwrap_or_default();
                let idx = msg.strip_prefix("event ").and_then(|t| t.split(':').next()).and_then(|i| i.trim().parse::<usize>().ok());
                match idx {
                    Some(i) if i < n => {
                        q.remove(i);
                        dropped += 1;
                    }
                    _ if n == 1 => {
                        q.remove(0);
                        dropped += 1;
                    }
                    _ => size = 1,
                }
            }
            401 => return out(&q, sent, dropped, Some("token_refused"), Some("the check-in code is no longer valid; ask the incident commander for a new one".into())),
            429 => return out(&q, sent, dropped, Some("slow_down"), Some("the FCU asked us to slow down".into())),
            507 => return out(&q, sent, dropped, Some("full"), Some("the incident record is full".into())),
            st => return out(&q, sent, dropped, Some("refused"), Some(format!("the FCU answered HTTP {st}"))),
        }
    }
    out(&q, sent, dropped, None, None)
}

/// Background: every 30 s, if anything is waiting and the token was not refused, try to send it.
pub fn spawn_flusher(dir: PathBuf) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            if read_json(&dir.join(STATE))["token_refused"] == true {
                continue;
            }
            let waiting = { let _g = QLOCK.lock().await; !queue_lines(&dir).is_empty() };
            if waiting {
                let _ = flush(&dir).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct Fcu {
        got: Arc<Mutex<Vec<Value>>>,
        down: Arc<Mutex<bool>>,
        revoked: Arc<Mutex<bool>>,
    }

    /// A stand-in FCU with the contract's behaviour: bearer token, batch, 400 naming the bad event.
    async fn mock() -> (String, Fcu) {
        use axum::extract::State as S;
        let f = Fcu::default();
        async fn ingest(S(f): S<Fcu>, h: HeaderMap, Json(b): Json<Value>) -> Response {
            if *f.down.lock().unwrap() {
                return (StatusCode::BAD_GATEWAY, "down").into_response();
            }
            if h.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer fcu1.thom.secret0123") || *f.revoked.lock().unwrap() {
                return (StatusCode::UNAUTHORIZED, Json(json!({"error": "token revoked"}))).into_response();
            }
            let evs = b["events"].as_array().cloned().unwrap_or_else(|| vec![b.clone()]);
            for (i, e) in evs.iter().enumerate() {
                if e["lat"].as_f64() == Some(89.5) {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("event {i}: lat out of range")}))).into_response();
                }
            }
            f.got.lock().unwrap().extend(evs.iter().cloned());
            Json(json!({"ok": true, "stored": evs.len()})).into_response()
        }
        async fn redeem(Json(b): Json<Value>) -> Response {
            if b["code"] == "ABCD-2345" {
                Json(json!({"base": null, "incident": "MINE-TEST", "token": "fcu1.thom.secret0123"})).into_response()
            } else {
                (StatusCode::NOT_FOUND, Json(json!({"error": "no"}))).into_response()
            }
        }
        let app = Router::new().route("/team/api/checkin", post(ingest)).route("/team/api/checkin/redeem", post(redeem)).with_state(f.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/team/", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (url, f)
    }

    fn app(dir: &std::path::Path) -> Router {
        let hw = nautik9_core::hardware::HardwareProfile::detect_or_scaffold(Some("s25ultra"));
        let state = crate::AppState::test_state(dir, hw, "http://100.64.1.2:9122");
        routes().with_state(state).layer(Extension(Runtime { config_dir: dir.to_path_buf(), secret: "t".into() }))
    }
    async fn call(a: &Router, m: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let _flags = crate::NET_FLAGS.read().await;
        let b = Request::builder().method(m).uri(uri);
        let req = match body { Some(j) => b.header("content-type", "application/json").body(Body::from(j.to_string())).unwrap(), None => b.body(Body::empty()).unwrap() };
        let r = a.clone().oneshot(req).await.unwrap();
        let st = r.status();
        (st, serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap_or(Value::Null))
    }

    #[test]
    fn the_qr_link_parses_and_other_links_do_not() {
        let (b, i, t) = parse_link("fcu://checkin?base=https%3A%2F%2Fexample.org%2Fteam%2F&incident=MINE-1&token=fcu1.a.b").unwrap();
        assert_eq!((b.as_str(), i.as_str(), t.as_str()), ("https://example.org/team/", "MINE-1", "fcu1.a.b"));
        assert!(parse_link("https://example.org/?base=x&incident=y&token=z").is_none());
        assert!(parse_link("fcu://checkin?base=ftp%3A%2F%2Fx&incident=y&token=z").is_none());
        assert_eq!(norm_base("https://x.org/team").as_deref(), Some("https://x.org/team/"));
    }

    #[test]
    fn events_carry_device_time_and_identity_and_bad_ones_are_refused() {
        let s = json!({"device_id": "nk9-abc", "incident": "MINE-1", "person": "Sam", "imei": "356789012345678", "device_label": "S25"});
        let e = make_event(&json!({"event": "ping", "lat": 43.0, "lon": -87.9, "accuracy_m": 6.0, "battery": 71.4, "time_ms": 1795000000000i64}), &s).unwrap();
        assert_eq!(e["ts"], "2026-11-18T11:06:40.000Z");
        assert_eq!((e["device_id"].as_str(), e["imei"].as_str(), e["incident_id"].as_str(), e["battery"].as_i64()), (Some("nk9-abc"), Some("356789012345678"), Some("MINE-1"), Some(71)));
        assert!(make_event(&json!({"event": "ping"}), &s).is_err(), "a ping needs a position");
        assert!(make_event(&json!({"event": "in", "lat": 1.0}), &s).is_err(), "both or neither");
        assert!(make_event(&json!({"event": "dance"}), &s).is_err());
        assert!(make_event(&json!({"event": "in"}), &s).unwrap()["ts"].as_str().unwrap().ends_with('Z'), "no fix: in still goes, with the phone's time");
    }

    #[tokio::test]
    async fn code_in_ping_out_with_an_outage_in_the_middle_arrives_in_order() {
        let d = tempfile::tempdir().unwrap();
        let (url, f) = mock().await;
        let a = app(d.path());
        let (s, v) = call(&a, "POST", "/api/checkin/event", Some(json!({"event": "in"}))).await;
        assert_eq!((s, v["kind"].as_str()), (StatusCode::CONFLICT, Some("not_set_up")));
        let (s, _) = call(&a, "POST", "/api/checkin/redeem", Some(json!({"base": url, "code": "WXYZ-0000"}))).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, v) = call(&a, "POST", "/api/checkin/redeem", Some(json!({"base": url, "code": "abcd-2345"}))).await;
        assert!(s == StatusCode::OK && v["incident"] == "MINE-TEST", "{v}");
        let (s, _) = call(&a, "POST", "/api/checkin/settings", Some(json!({"person": "Sam", "imei": "35 678901 234567 8", "device_label": "Sam's phone"}))).await;
        assert_eq!(s, StatusCode::OK);
        let (_, g) = call(&a, "GET", "/api/checkin/settings", None).await;
        assert!(g["configured"] == true && g["imei_tail"] == "5678" && !g.to_string().contains("secret0123") && !g.to_string().contains("356789"), "{g}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.path().join(TOKEN)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let t0 = 1795000000000i64;
        let (_, v) = call(&a, "POST", "/api/checkin/event", Some(json!({"event": "in", "lat": 43.0, "lon": -87.9, "time_ms": t0}))).await;
        assert_eq!(v["flush"]["sent"], 1, "{v}");
        *f.down.lock().unwrap() = true;
        for k in 1..=3 {
            let (_, v) = call(&a, "POST", "/api/checkin/event", Some(json!({"event": "ping", "lat": 43.0 + k as f64 * 1e-4, "lon": -87.9, "time_ms": t0 + k * 30000}))).await;
            assert_eq!((v["flush"]["sent"].as_u64(), v["flush"]["queued"].as_u64()), (Some(0), Some(k as u64)), "kept while the site is down: {v}");
        }
        *f.down.lock().unwrap() = false;
        let (_, v) = call(&a, "POST", "/api/checkin/event", Some(json!({"event": "out", "lat": 43.0004, "lon": -87.9, "time_ms": t0 + 120000}))).await;
        assert_eq!((v["flush"]["sent"].as_u64(), v["flush"]["queued"].as_u64()), (Some(4), Some(0)), "{v}");
        let got = f.got.lock().unwrap().clone();
        let seq: Vec<&str> = got.iter().map(|e| e["event"].as_str().unwrap()).collect();
        assert_eq!(seq, ["in", "ping", "ping", "ping", "out"], "oldest first");
        assert!(got.iter().all(|e| e["imei"] == "356789012345678" && e["person"] == "Sam" && e["incident_id"] == "MINE-TEST"));
        assert_eq!(got[1]["ts"], "2026-11-18T11:07:10.000Z", "the queued ping keeps the phone's time, not the send time");
    }

    #[tokio::test]
    async fn a_bad_event_is_dropped_not_retried_and_a_revoked_token_stops_sending() {
        let d = tempfile::tempdir().unwrap();
        let (url, f) = mock().await;
        let a = app(d.path());
        let link = format!("fcu://checkin?base={}&incident=MINE-TEST&token=fcu1.thom.secret0123", url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>());
        let (s, _) = call(&a, "POST", "/api/checkin/settings", Some(json!({"link": link}))).await;
        assert_eq!(s, StatusCode::OK);
        *f.down.lock().unwrap() = true;
        for lat in [43.0, 89.5, 43.1] {
            call(&a, "POST", "/api/checkin/event", Some(json!({"event": "ping", "lat": lat, "lon": -87.9}))).await;
        }
        *f.down.lock().unwrap() = false;
        let (_, v) = call(&a, "POST", "/api/checkin/flush", None).await;
        assert_eq!((v["sent"].as_u64(), v["dropped"].as_u64(), v["queued"].as_u64()), (Some(2), Some(1), Some(0)), "{v}");
        *f.revoked.lock().unwrap() = true;
        let (_, v) = call(&a, "POST", "/api/checkin/event", Some(json!({"event": "out"}))).await;
        assert_eq!((v["flush"]["kind"].as_str(), v["flush"]["queued"].as_u64()), (Some("token_refused"), Some(1)), "{v}");
        let (_, g) = call(&a, "GET", "/api/checkin/settings", None).await;
        assert_eq!(g["state"]["token_refused"], true);
        call(&a, "POST", "/api/checkin/forget", None).await;
        let (_, g) = call(&a, "GET", "/api/checkin/settings", None).await;
        assert!(g["configured"] == false && g["queued"] == 0 && !d.path().join(TOKEN).exists(), "{g}");
    }
}
