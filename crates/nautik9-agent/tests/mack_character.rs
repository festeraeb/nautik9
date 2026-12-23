//! Mack in the app is Familiar's Mack: the system prompt carries the Mack pack from familiar-core, and Mack's Familiar memory for
//! the person talking (named with "this is Grandma", else the owner), never another person's file.

use axum::{routing::post, Json, Router};
use familiar_core::memory::{append, MemoryItem};
use nautik9_agent::store::Store;
use nautik9_agent::tools::ToolCtx;
use nautik9_agent::{Agent, AgentConfig};
use nautik9_lemonade::{LemonadeConfig, LemonadeModule, Provider};
use nautik9_wayfinder::WayfinderVault;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

async fn mock(seen: Arc<Mutex<Vec<Value>>>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(req): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(req.clone());
                Json(json!({"model": "mock-1", "choices": [{"message": {"role": "assistant", "content": "Woof."}, "finish_reason": "stop"}]}))
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}/v1")
}

fn item(who: &str, text: &str, private: bool) -> MemoryItem {
    MemoryItem { at: 1, who: who.into(), text: text.into(), kind: "story".into(), private }
}

async fn system_of(user: &str, owner: bool, dir: &std::path::Path) -> String {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let base = mock(seen.clone()).await;
    let llm = LemonadeModule::new(LemonadeConfig {
        providers: vec![Provider { name: "mock".into(), base_url: base, model: Some("mock-1".into()), api_key: None, offline: false, headers: None, nexus: None }],
        timeout_seconds: 10,
        max_tokens: 64,
    });
    let ctx = ToolCtx {
        vault: Arc::new(WayfinderVault::in_memory().unwrap()),
        store: Store::in_memory().unwrap(),
        http: reqwest::Client::new(),
        secrets: Arc::new(Default::default()),
        search: Arc::new(vec![]),
        owner,
        mcp_local: Arc::new(Default::default()),
        memory: Arc::new(nautik9_agent::memory::MemoryIndex::in_memory(None).unwrap()),
    };
    let cfg = AgentConfig { character_dir: Some(dir.to_path_buf()), ..AgentConfig::default() };
    let a = Agent::new(Arc::new(llm), ctx, cfg);
    let r = a.turn(None, user, owner).await.unwrap();
    assert_eq!(r.reply.as_deref(), Some("Woof."));
    let req = seen.lock().unwrap()[0].clone();
    req["messages"][0]["content"].as_str().unwrap().to_string()
}

fn memory_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let m = d.path();
    append(&m.join("people/grandma.jsonl"), &item("grandma", "Grandma keeps the blanket by the stove", false)).unwrap();
    append(&m.join("people/thom.jsonl"), &item("thom", "Thom is planning a surprise for the boat", false)).unwrap();
    append(&m.join("people/thom.jsonl"), &item("thom", "Thom's bank PIN is in the drawer", true)).unwrap();
    append(&m.join("lore.jsonl"), &item("thom", "Mack once stole a whole hamburger off the grill", false)).unwrap();
    d
}

#[tokio::test]
async fn a_named_speaker_gets_mack_and_her_own_memories_only() {
    let d = memory_dir();
    let sys = system_of("Hi Mack, this is Grandma. Do you still like hamburger?", true, d.path()).await;
    assert!(sys.contains("Hungarian vizsla"), "Familiar's Mack pack is the persona: {sys}");
    assert!(!sys.contains("Mighty Mack, Thom's NautiDog"), "the old one-line persona is gone");
    assert!(sys.contains("blanket by the stove"), "Grandma's own memory");
    assert!(sys.contains("whole hamburger"), "lore that shares a word with the talk");
    assert!(sys.contains("talking with: grandma"));
    assert!(!sys.contains("surprise for the boat"), "Thom's private item leaked to Grandma");
}

#[tokio::test]
async fn the_owner_is_thom_when_nobody_says_a_name() {
    let d = memory_dir();
    let sys = system_of("What's the weather like for sailing?", true, d.path()).await;
    assert!(sys.contains("surprise for the boat"), "the owner's own memory");
    assert!(!sys.contains("bank PIN"), "a private item went into a prompt that may reach a hosted model");
    assert!(!sys.contains("blanket by the stove"));
}

#[tokio::test]
async fn others_get_mack_but_no_memory() {
    let d = memory_dir();
    let sys = system_of("this is Grandma", false, d.path()).await;
    assert!(sys.contains("Hungarian vizsla"));
    assert!(!sys.contains("blanket by the stove") && !sys.contains("whole hamburger"), "non-owner callers get no memory");
}
