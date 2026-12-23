//! The search and rescue alarm. The home's alarm sender posts to a Buzz room (`home.rs`) when a real
//! case starts; this module reads that room over the Nexus and hands new alarms to the Java side,
//! which sounds the siren (SarAlarm.java). What the phone did goes back to the same room, so the
//! case page shows whether the alarm sounded and was answered.
//!
//!   GET  /api/alarm/pending             {alarms: [{case, kind, test}], link}   what should sound now
//!   POST /api/alarm/check               read the room now, then the same answer as `pending`
//!   POST /api/alarm/sounding {case}     the siren is on
//!   POST /api/alarm/answered {case}     the owner pressed "I'm awake": never sounds again
//!   POST /api/alarm/test     {quiet?}   an alarm made on this phone, to try it; tells nobody
//!
//! Room messages (JSON in the body). From the alarm sender: {"alarm": case, "kind": words} and
//! {"stop": case}. From this phone, as `nautik9`: {"case": case, "state": "sounding"|"answered"}.
//! An alarm older than 24 h (the length of a mission) does not sound. Answers are kept in
//! `<config>/alarm.json` and sent again until home has them.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::AppState;

const ME: &str = "nautik9";
/// Everyone who may take a real case: the main machine, and the one that takes over while it is down. Read side by
/// side, so a dead one never holds the other up. A case is answered at the home that called; at the main machine when
/// none is known.
const HOMES: usize = 2;
fn conf() -> &'static crate::home::Alarm { &crate::home::HOME.alarm }
const POLL_SECS: u64 = 15;
const MAX_AGE_MS: i64 = 24 * 3_600_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Alarm { pub case: String, pub kind: String, pub quiet: bool, pub test: bool }

/// Which cases should sound now. Pure. `answered`: what this phone has answered itself.
pub fn to_sound(messages: &[Value], answered: &BTreeSet<String>, now_ms: i64) -> Vec<Alarm> {
    let read = |m: &Value| -> Option<(String, Value, i64)> {
        let at = m["created_at"].as_str().and_then(|s| s.parse().ok()).or_else(|| m["created_at"].as_i64())?;
        Some((m["sender"].as_str()?.to_string(), serde_json::from_str(m["body"].as_str()?).ok()?, at))
    };
    let all: Vec<_> = messages.iter().filter_map(read).collect();
    let mut off = answered.clone();
    for (who, b, _) in &all {
        if who == conf().door.as_str() { off.extend(b["stop"].as_str().map(str::to_string)); }
        if who == ME && b["state"] == "answered" { off.extend(b["case"].as_str().map(str::to_string)); }
    }
    let mut out: Vec<Alarm> = vec![];
    for (who, b, at) in &all {
        let Some(case) = b["alarm"].as_str().filter(|_| who == conf().door.as_str() && now_ms - at < MAX_AGE_MS) else { continue };
        if off.contains(case) || out.iter().any(|a| a.case == case) { continue; }
        out.push(Alarm { case: case.into(), kind: b["kind"].as_str().unwrap_or("search").chars().take(60).collect(), quiet: b["quiet"] == true, test: false });
    }
    out
}

/// What must outlive a restart: the cases answered here, and what home has not been told yet.
#[derive(Clone, Debug, Default)]
pub struct Kept { pub answered: BTreeSet<String>, pub outbox: Vec<(String, String)> }

impl Kept {
    pub fn load(dir: &Path) -> Kept {
        let v: Value = std::fs::read_to_string(dir.join("alarm.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
        Kept {
            answered: v["answered"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect(),
            outbox: v["outbox"].as_array().into_iter().flatten().filter_map(|x| Some((x[0].as_str()?.to_string(), x[1].as_str()?.to_string()))).collect(),
        }
    }
    pub fn save(&self, dir: &Path) {
        let tmp = dir.join("alarm.json.new");
        let r = std::fs::write(&tmp, json!({"answered": self.answered, "outbox": self.outbox}).to_string()).and_then(|_| std::fs::rename(&tmp, dir.join("alarm.json")));
        if let Err(e) = r { eprintln!("SAR alarm: cannot save alarm.json: {e}"); }
    }
    pub fn say(&mut self, case: &str, state: &str) {
        if state == "answered" { self.answered.insert(case.into()); }
        let line = (case.to_string(), state.to_string());
        if !self.outbox.contains(&line) { self.outbox.push(line); }
    }
}

/// What one home said last. Kept while it is silent: a siren must go on when the machine that called goes down.
#[derive(Default)]
struct Home { messages: Vec<Value>, last_ok_ms: i64, error: String }

#[derive(Default)]
struct Now { dir: PathBuf, kept: Kept, homes: [Home; HOMES], home: Vec<Alarm>, test: Option<Alarm> }

impl Now {
    fn again(&mut self) {
        let all: Vec<Value> = self.homes.iter().flat_map(|h| h.messages.iter().cloned()).collect();
        self.home = to_sound(&all, &self.kept.answered, ms());
    }
}

/// Which home gets the answer for `case`: the one whose feed holds its alarm, else the first.
fn owner(feeds: &[&[Value]], case: &str) -> usize {
    let called = |m: &Value| m["sender"] == conf().door.as_str() && m["body"].as_str().and_then(|b| serde_json::from_str::<Value>(b).ok()).is_some_and(|b| b["alarm"] == case);
    feeds.iter().position(|f| f.iter().any(called)).unwrap_or(0)
}

fn now() -> &'static Mutex<Now> { static N: OnceLock<Mutex<Now>> = OnceLock::new(); N.get_or_init(Default::default) }
fn lock() -> std::sync::MutexGuard<'static, Now> { now().lock().unwrap_or_else(|e| e.into_inner()) }
fn ms() -> i64 { chrono::Utc::now().timestamp_millis() }

/// Reads one home's room and sends what it has not heard.
async fn read_room(i: usize) -> Result<(), String> {
    let (peer, port) = &conf().homes[i];
    let port = *port;
    let (base, _) = tokio::task::spawn_blocking(move || crate::nexus_api::mesh_base(peer, port)).await.map_err(|e| e.to_string())??;
    let c = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string())?;
    let short = |e: reqwest::Error| e.without_url().to_string();
    let v: Value = c.get(format!("{base}/board/messages?channel={}&limit=100", conf().room)).send().await.map_err(short)?.error_for_status().map_err(short)?.json().await.map_err(short)?;
    let messages = v["messages"].as_array().cloned().ok_or("the room's answer has no messages")?;
    let waiting: Vec<(String, String)> = {
        let mut n = lock();
        n.homes[i].messages = messages;
        n.homes[i].last_ok_ms = ms();
        n.again();
        let feeds: Vec<&[Value]> = n.homes.iter().map(|h| h.messages.as_slice()).collect();
        n.kept.outbox.iter().filter(|(case, _)| owner(&feeds, case) == i).cloned().collect()
    };
    for (case, state) in waiting {
        let body = json!({"case": case, "state": state}).to_string();
        c.post(format!("{base}/board/message")).json(&json!({"sender": ME, "channel": conf().room, "body": body})).send().await.map_err(short)?.error_for_status().map_err(short)?;
        let mut n = lock();
        n.kept.outbox.retain(|l| *l != (case.clone(), state.clone()));
        n.kept.save(&n.dir);
    }
    Ok(())
}

/// One read of a home at a time.
async fn check_home(i: usize) {
    static ONE: [tokio::sync::Mutex<()>; HOMES] = [const { tokio::sync::Mutex::const_new(()) }; HOMES];
    let _one = ONE[i].lock().await;
    let e = tokio::time::timeout(Duration::from_secs(25), read_room(i)).await.unwrap_or_else(|_| Err("no answer in 25 s".into())).err().unwrap_or_default();
    let mut n = lock();
    if e != n.homes[i].error { println!("SAR alarm: {}", if e.is_empty() { format!("listening to {}", conf().homes[i].0) } else { format!("{} cannot be read: {e}", conf().homes[i].0) }); }
    n.homes[i].error = e;
}

async fn check() { tokio::join!(check_home(0), check_home(1)); }

pub fn spawn(dir: PathBuf) {
    { let mut n = lock(); n.kept = Kept::load(&dir); n.dir = dir; }
    // a loop for each home: a slow one does not slow the other
    for i in 0..HOMES { tokio::spawn(async move { loop { check_home(i).await; tokio::time::sleep(Duration::from_secs(POLL_SECS)).await; } }); }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/alarm/pending", get(pending)).route("/api/alarm/check", post(check_now)).route("/api/alarm/test", post(test))
        .route("/api/alarm/sounding", post(sounding)).route("/api/alarm/answered", post(answered))
}

async fn pending(State(_): State<AppState>) -> Json<Value> {
    let n = lock();
    let alarms: Vec<Value> = n.home.iter().chain(&n.test).map(|a| json!({"case": a.case, "kind": a.kind, "quiet": a.quiet, "test": a.test})).collect();
    Json(json!({"alarms": alarms, "link": {
        "last_ok_ms": n.homes.iter().map(|h| h.last_ok_ms).max(), "unsent": n.kept.outbox.len(),
        "error": if n.homes.iter().any(|h| h.error.is_empty()) { "" } else { &n.homes[0].error },
        "homes": n.homes.iter().zip(&conf().homes).map(|(h, (name, _))| json!({"name": name, "last_ok_ms": h.last_ok_ms, "error": h.error})).collect::<Vec<_>>() }}))
}

/// For the once-a-minute wake-up: answers within 4 s even when home is slow (the read goes on).
async fn check_now(s: State<AppState>) -> Json<Value> {
    let _ = tokio::time::timeout(Duration::from_secs(4), tokio::spawn(check())).await;
    pending(s).await
}

async fn test(State(_): State<AppState>, Json(p): Json<Value>) -> Json<Value> {
    lock().test = Some(Alarm { case: "test".into(), kind: "this is a test".into(), quiet: p["quiet"] == true, test: true });
    Json(json!({"ok": true}))
}

fn said(p: &Value, state: &str) -> Response {
    let Some(case) = p["case"].as_str().filter(|c| !c.is_empty() && c.len() < 100) else { return (StatusCode::BAD_REQUEST, "no case").into_response() };
    let mut n = lock();
    if case == "test" { if state == "answered" { n.test = None; } } else {
        n.kept.say(case, state);
        if state == "answered" { n.home.retain(|a| a.case != case); }
        n.kept.save(&n.dir);
        tokio::spawn(check());
    }
    Json(json!({"ok": true})).into_response()
}
async fn sounding(State(_): State<AppState>, Json(p): Json<Value>) -> Response { said(&p, "sounding") }
async fn answered(State(_): State<AppState>, Json(p): Json<Value>) -> Response { said(&p, "answered") }

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_797_834_600_000;
    fn m(sender: &str, mins_ago: i64, body: Value) -> Value {
        json!({"sender": sender, "created_at": (NOW - mins_ago * 60_000).to_string(), "body": body.to_string()})
    }
    fn ring(msgs: &[Value], answered: &[&str]) -> Vec<String> {
        to_sound(msgs, &answered.iter().map(|s| s.to_string()).collect(), NOW).into_iter().map(|a| a.case).collect()
    }

    #[test]
    fn a_new_case_sounds_until_it_is_answered() {
        let r = [m(&conf().door, 1, json!({"alarm": "c1", "kind": "boat"}))];
        assert_eq!(ring(&r, &[]), ["c1"]);
        assert!(ring(&r, &["c1"]).is_empty(), "answered on this phone, even if home has not heard yet");
        let r = [r[0].clone(), m("nautik9", 0, json!({"case": "c1", "state": "answered"}))];
        assert!(ring(&r, &[]).is_empty(), "answered before a reinstall");
        let r = [r[0].clone(), m("nautik9", 0, json!({"case": "c1", "state": "sounding"}))];
        assert_eq!(ring(&r, &[]), ["c1"], "sounding is not an answer");
    }

    #[test]
    fn an_ended_case_and_an_old_one_do_not_sound() {
        // the stop may arrive before the alarm: home sends an undelivered alarm again later
        assert!(ring(&[m(&conf().door, 5, json!({"stop": "c1"})), m(&conf().door, 1, json!({"alarm": "c1", "kind": "boat"}))], &[]).is_empty());
        assert!(ring(&[m(&conf().door, 25 * 60, json!({"alarm": "c1", "kind": "boat"}))], &[]).is_empty());
        assert_eq!(ring(&[m(&conf().door, 23 * 60, json!({"alarm": "c1", "kind": "boat"}))], &[]), ["c1"], "a phone that was off all day still sounds");
    }

    #[test]
    fn only_the_door_can_sound_it_and_nonsense_is_ignored() {
        let r = [m("ori-ops", 1, json!({"alarm": "c1", "kind": "boat"})), json!({"sender": conf().door, "body": "hello"}), json!({}), m(&conf().door, 1, json!({"alarm": 5}))];
        assert!(ring(&r, &[]).is_empty());
        let r = [m(&conf().door, 1, json!({"alarm": "c1", "kind": "boat"})), m(&conf().door, 1, json!({"alarm": "c1", "kind": "boat"}))];
        assert_eq!(ring(&r, &[]).len(), 1, "sent twice sounds once");
    }

    #[test]
    fn a_case_taken_on_the_stand_in_sounds_and_is_answered_there() {
        let (main, standby) = ([m(&conf().door, 9, json!({"alarm": "c1", "kind": "boat"}))], [m(&conf().door, 1, json!({"alarm": "c2", "kind": "person"}))]);
        assert_eq!(owner(&[&main, &standby], "c2"), 1);
        assert_eq!(owner(&[&main, &standby], "c1"), 0);
        assert_eq!(owner(&[&[], &standby], "c9"), 0, "nobody knows it: the main machine is told");
        let mut n = Now::default();
        n.homes[0].messages = vec![m(&conf().door, 0, json!({"alarm": "old", "kind": "boat"}))];
        n.homes[1].messages = vec![json!({"sender": conf().door, "created_at": ms().to_string(), "body": json!({"alarm": "c2", "kind": "person"}).to_string()})];
        n.again();
        assert!(n.home.iter().any(|a| a.case == "c2"), "the standby alone is enough");
        n.homes[0].messages = vec![json!({"sender": conf().door, "created_at": ms().to_string(), "body": json!({"stop": "c2"}).to_string()})];
        n.again();
        assert!(n.home.is_empty(), "ended on the main machine after it came back");
    }

    #[test]
    fn answers_survive_a_restart_and_wait_until_home_has_them() {
        let d = tempfile::tempdir().unwrap();
        let mut k = Kept::load(d.path());
        k.say("c1", "sounding"); k.say("c1", "sounding"); k.say("c1", "answered");
        k.save(d.path());
        let k = Kept::load(d.path());
        assert!(k.answered.contains("c1"));
        assert_eq!(k.outbox, [("c1".to_string(), "sounding".to_string()), ("c1".to_string(), "answered".to_string())]);
    }
}
