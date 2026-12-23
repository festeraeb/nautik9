//! The owner's side of the queue, plans, model router, vault map and Jade Lisp (`nautik9_agent::
//! {queue, gantt, router, loci, lisp}`). Everything here acts as the owner; the model reaches the
//! same things only through its tools, which carry the limits.
//!
//!   GET  /api/queue                          settings, tasks, history, what is left, one status line
//!   POST /api/queue/tasks                    add {title?, text, kind, tier?, at?, in_minutes?, due?}
//!   POST /api/queue/tasks/{id}               {action: pause|resume|cancel|done|next|allow|deny}
//!   POST /api/queue/settings                 a change, e.g. {on: true}
//!   POST /api/queue/stop                     end the slice that is running
//!   GET  /api/plans, POST /api/plans         names; create {name, title?}
//!   GET  /api/plans/{name}                   one plan for the chart
//!   POST /api/plans/{name}                   {op: add|update|link|unlink|remove|plan, ...}
//!   GET  /api/router, POST /api/router       settings and providers; replace the settings
//!   POST /api/router/test                    {message}: what the router would pick
//!   GET  /api/loci, POST /api/loci           the map; one command {action, ...}
//!   GET  /api/loci/{place}                   what is kept at a place
//!   POST /api/agent/lisp                     {code, args?, pure?, fuel?}

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use nautik9_agent::gantt::{self, By};
use nautik9_agent::{lisp, loci, queue, router, Agent};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::webxdc_api::Runtime;
use crate::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/queue", get(queue_get))
        .route("/api/queue/tasks", post(queue_add))
        .route("/api/queue/tasks/{id}", post(queue_act))
        .route("/api/queue/settings", post(queue_settings))
        .route("/api/queue/stop", post(queue_stop))
        .route("/api/plans", get(plans).post(plan_new))
        .route("/api/plans/{name}", get(plan_get).post(plan_op))
        .route("/api/router", get(router_get).post(router_set))
        .route("/api/router/test", post(router_test))
        .route("/api/loci", get(loci_get).post(loci_cmd))
        .route("/api/loci/{place}", get(loci_place))
        .route("/api/agent/lisp", post(lisp_run))
}

type Out = Result<Json<Value>, Response>;

fn bad(e: impl std::fmt::Display) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": e.to_string()}))).into_response()
}

fn agent(st: &AppState) -> Result<Arc<Agent>, Response> {
    st.agent.clone().map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": format!("agent unavailable: {e}")}))).into_response())
}

fn runner(st: &AppState) -> Result<Arc<queue::Runner>, Response> {
    agent(st)?;
    st.queue.clone().ok_or_else(|| (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok": false, "error": "the queue is not running"}))).into_response())
}

fn now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::Local::now().fixed_offset()
}

async fn view(r: &queue::Runner) -> Out {
    r.view(now()).await.map(Json).map_err(bad)
}

async fn queue_get(State(st): State<AppState>) -> Out {
    view(&*runner(&st)?).await
}

async fn queue_add(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    let r = runner(&st)?;
    r.touch();
    queue::update(&agent(&st)?.ctx.store, |s| s.add(&p, "owner", now().timestamp())).await.map_err(bad)?;
    view(&r).await
}

async fn queue_act(State(st): State<AppState>, Path(id): Path<u64>, Json(p): Json<Value>) -> Out {
    let r = runner(&st)?;
    r.touch();
    let act = p["action"].as_str().unwrap_or("");
    queue::update(&agent(&st)?.ctx.store, |s| s.act(id, act, true, now().timestamp())).await.map_err(bad)?;
    // A task put aside must not go on in the slice that is running.
    if ["pause", "cancel", "done"].contains(&act) {
        r.stop(Some(id));
    }
    view(&r).await
}

async fn queue_settings(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    let r = runner(&st)?;
    let on = queue::update(&agent(&st)?.ctx.store, |s| {
        s.settings = s.settings.patched(&p)?;
        Ok(s.settings.on)
    })
    .await
    .map_err(bad)?;
    if !on {
        r.stop(None);
    }
    view(&r).await
}

async fn queue_stop(State(st): State<AppState>) -> Out {
    let r = runner(&st)?;
    r.touch();
    r.stop(None);
    view(&r).await
}

async fn plans(State(st): State<AppState>) -> Out {
    gantt::names(&agent(&st)?.ctx).await.map(|n| Json(json!({"plans": n}))).map_err(bad)
}

async fn plan_new(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    let name = p["name"].as_str().unwrap_or("").trim();
    let plan = gantt::create(&agent(&st)?.ctx, name, p["title"].as_str()).await.map_err(bad)?;
    Ok(Json(plan.view(name, gantt::today())))
}

async fn plan_get(State(st): State<AppState>, Path(name): Path<String>) -> Out {
    let plan = gantt::load(&agent(&st)?.ctx, &name).await.map_err(bad)?;
    Ok(Json(plan.view(&name, gantt::today())))
}

async fn plan_op(State(st): State<AppState>, Path(name): Path<String>, Json(p): Json<Value>) -> Out {
    let (said, plan) = gantt::change(&agent(&st)?.ctx, &name, p["op"].as_str().unwrap_or(""), &p, By::Owner).await.map_err(bad)?;
    let mut v = plan.view(&name, gantt::today());
    v["said"] = json!(said);
    Ok(Json(v))
}

async fn router_get(State(st): State<AppState>) -> Out {
    let a = agent(&st)?;
    let s = router::settings(&a.ctx.store).await.map_err(bad)?;
    let p: Vec<Value> = a.llm.config.providers.iter().map(|p| json!({"name": p.name, "model": p.model})).collect();
    Ok(Json(json!({"settings": s, "providers": p, "picked_by_hand": nautik9_lemonade::preferred_model()})))
}

async fn router_set(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    router::save(&*agent(&st)?, p).await.map_err(bad)?;
    router_get(State(st)).await
}

async fn router_test(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    let a = agent(&st)?;
    let msg = p["message"].as_str().filter(|m| !m.trim().is_empty()).ok_or_else(|| bad("missing `message`"))?;
    let s = router::settings(&a.ctx.store).await.map_err(bad)?;
    if s.choices.len() < 2 {
        return Err(bad("list at least two models first"));
    }
    Ok(Json(router::pick(&a, &s, msg).await))
}

async fn loci_view(m: &loci::Map) -> Json<Value> {
    let places: Vec<Value> = loci::PLACES
        .iter()
        .filter_map(|p| loci::desk(p.1).ok().map(|(x, y)| json!({"id": p.1, "name": p.2, "about": p.3, "x": x, "y": y, "memories": m.memories.get(p.1).map_or(0, Vec::len)})))
        .collect();
    let mut v = json!(m);
    v["room"] = json!(loci::ROOM);
    v["places"] = json!(places);
    Json(v)
}

async fn loci_get(State(st): State<AppState>) -> Out {
    Ok(loci_view(&loci::get(&agent(&st)?.ctx.store).await.map_err(bad)?).await)
}

async fn loci_cmd(State(st): State<AppState>, Json(p): Json<Value>) -> Out {
    let (said, m) = loci::command(&agent(&st)?.ctx.store, &p, "owner").await.map_err(bad)?;
    let mut v = loci_view(&m).await;
    v["result"] = json!(said);
    Ok(v)
}

/// What is kept at a place: its memories, some real things of that kind, and the tabs that hold them.
async fn loci_place(State(st): State<AppState>, Path(id): Path<String>) -> Out {
    let a = agent(&st)?;
    let place = loci::PLACES.iter().find(|p| p.1 == id).ok_or_else(|| bad(format!("no place `{id}`")))?;
    let m = loci::get(&a.ctx.store).await.map_err(bad)?;
    let item = |t: &str, s: &str| json!({"text": t.chars().take(160).collect::<String>(), "sub": s.chars().take(200).collect::<String>()});
    let notes = |prefix: &'static str| {
        let v = a.ctx.vault.clone();
        async move {
            let mut n: Vec<String> = v.list_items().await.map_err(bad)?.into_iter().map(|n| n.title).filter(|t| t.trim_start_matches('/').starts_with(prefix)).collect();
            n.sort();
            Ok::<_, Response>(n)
        }
    };
    let (items, tabs): (Vec<Value>, &[&str]) = match place.1 {
        "vault" => (notes("Jade/").await?.iter().filter(|t| !t.trim_start_matches('/')[5..].contains('/')).map(|t| item(t, "note")).collect(), &["vault"]),
        "agents" => {
            let r = router::settings(&a.ctx.store).await.map_err(bad)?;
            let mut v = vec![item(if r.on { "The model router is on" } else { "The model router is off" }, "Settings")];
            v.extend(a.llm.config.providers.iter().map(|p| item(&p.name, p.model.as_deref().unwrap_or("the model it has loaded"))));
            (v, &["lemonade", "settings"])
        }
        "tools" => (a.tools.names().iter().filter_map(|n| a.tools.get(n)).map(|t| item(t.name(), t.description())).collect(), &["auto", "servers"]),
        "bench" => {
            let q = queue::get(&a.ctx.store).await.map_err(bad)?;
            (q.tasks.iter().filter(|t| matches!(t.state, queue::St::Ready | queue::St::Paused | queue::St::Blocked)).map(|t| item(&t.title, &t.note)).collect(), &["queue"])
        }
        "archive" => (a.ctx.store.list_sessions().await.map_err(bad)?.iter().take(30).map(|s| item(&s.title, &s.updated_at)).collect(), &["lemonade"]),
        "stacks" => (notes("").await?.iter().filter(|t| !t.trim_start_matches('/').starts_with("Jade/")).take(60).map(|t| item(t, "note")).collect(), &["vault"]),
        "fleet" => (vec![], &["fleet", "servers", "nexus"]),
        "comms" => (vec![], &["sms", "mail", "buzz", "lemonade"]),
        "deck" => {
            let mut v: Vec<Value> = nautik9_agent::schedule::Schedules::new(&a.ctx.store).list().await.map_err(bad)?.iter().map(|s| { let s = json!(s); item(s["prompt"].as_str().unwrap_or("schedule"), s["spec"].as_str().unwrap_or("")) }).collect();
            v.extend(gantt::names(&a.ctx).await.map_err(bad)?.iter().map(|n| item(n, "plan")));
            (v, &["plans", "auto"])
        }
        "lockers" => {
            let q = queue::get(&a.ctx.store).await.map_err(bad)?;
            (q.history.iter().rev().take(30).map(|h| item(&h.title, &h.result)).collect(), &["queue"])
        }
        _ => (vec![], &["nexus", "apps", "godseye"]),
    };
    Ok(Json(json!({"id": place.1, "name": place.2, "about": place.3, "memories": m.memories.get(place.1), "items": items, "tabs": tabs})))
}

async fn lisp_run(State(st): State<AppState>, Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Out {
    let a = agent(&st)?;
    let code = p["code"].as_str().filter(|c| !c.trim().is_empty()).ok_or_else(|| bad("missing `code`"))?;
    let cfg = crate::agent_api::script_config(&rt.config_dir).map_err(bad)?;
    let r = lisp::run(&a, &cfg, code.to_string(), p["args"].clone(), p["pure"].as_bool().unwrap_or(false), p["fuel"].as_u64()).await;
    Ok(Json(json!(r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn app(dir: &std::path::Path) -> Router {
        let hw = nautik9_core::hardware::HardwareProfile::detect_or_scaffold(Some("s25ultra"));
        let mut st = AppState::test_state(dir, hw, "http://127.0.0.1:1");
        let a = crate::agent_api::build_agent(dir, &dir.join("vault.db"), st.lemonade.clone(), Default::default()).unwrap();
        st.queue = Some(queue::Runner::new(a.clone()));
        st.agent = Ok(a);
        routes().layer(Extension(Runtime { config_dir: dir.to_path_buf(), secret: "t".into() })).with_state(st)
    }

    async fn call(app: &Router, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let b = Request::builder().uri(uri);
        let req = match body {
            Some(j) => b.method("POST").header("content-type", "application/json").body(Body::from(j.to_string())).unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let r = app.clone().oneshot(req).await.unwrap();
        let s = r.status();
        (s, serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn the_queue_is_off_until_the_owner_turns_it_on() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let (_, v) = call(&a, "/api/queue", None).await;
        assert_eq!(v["settings"]["on"], false);
        let (s, v) = call(&a, "/api/queue/tasks", Some(json!({"text": "count the notes"}))).await;
        assert_eq!((s, v["tasks"][0]["by"].as_str()), (StatusCode::OK, Some("owner")), "{v}");
        let (_, v) = call(&a, "/api/queue/tasks/1", Some(json!({"action": "pause"}))).await;
        assert_eq!(v["tasks"][0]["state"], "paused");
        let (s, v) = call(&a, "/api/queue/tasks/1", Some(json!({"action": "explode"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        let (_, v) = call(&a, "/api/queue/settings", Some(json!({"on": true}))).await;
        assert_eq!(v["settings"]["on"], true);
        let (s, _) = call(&a, "/api/queue/settings", Some(json!({"nope": 1}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn plans_are_made_changed_and_checked() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        assert_eq!(call(&a, "/api/plans", Some(json!({"name": "boat", "title": "Fit out"}))).await.0, StatusCode::OK);
        call(&a, "/api/plans/boat", Some(json!({"op": "add", "name": "Sand", "start": "2027-04-01", "days": 3}))).await;
        let (_, v) = call(&a, "/api/plans/boat", Some(json!({"op": "add", "name": "Paint", "deps": ["t1"]}))).await;
        assert_eq!(v["tasks"][1]["start"], "2027-04-04", "{v}");
        let (s, _) = call(&a, "/api/plans/boat", Some(json!({"op": "link", "id": "t1", "after": "t2"}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "a circle is refused");
        let (_, v) = call(&a, "/api/plans", None).await;
        assert_eq!(v["plans"], json!(["boat"]));
        assert_eq!(call(&a, "/api/plans/none", None).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn map_router_and_lisp_answer() {
        let d = tempfile::tempdir().unwrap();
        let a = app(d.path());
        let (_, v) = call(&a, "/api/loci", Some(json!({"action": "remember", "place": "stacks", "text": "the spare key"}))).await;
        assert_eq!(v["memories"]["stacks"][0]["by"], "owner", "{v}");
        for p in loci::PLACES {
            let (s, v) = call(&a, &format!("/api/loci/{}", p.1), None).await;
            assert_eq!(s, StatusCode::OK, "{}: {v}", p.1);
        }
        let (_, v) = call(&a, "/api/router", None).await;
        assert_eq!(v["settings"]["on"], false);
        let (s, _) = call(&a, "/api/router", Some(json!({"on": true, "choices": []}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "nothing to choose from");
        let (_, v) = call(&a, "/api/agent/lisp", Some(json!({"code": "(+ 1 (:x args))", "args": {"x": 2}}))).await;
        assert_eq!(v["result"], "3", "{v}");
        let (_, v) = call(&a, "/api/agent/lisp", Some(json!({"code": "(write-file \"a\" \"b\")"}))).await;
        assert!(v["error"].as_str().unwrap().contains("scripts.write"), "{v}");
        let (_, v) = call(&a, "/api/agent/lisp", Some(json!({"code": "(tool/list)"}))).await;
        assert_eq!(v["ok"], true, "{v}");
    }
}
