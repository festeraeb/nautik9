//! The Mail tab: mailboxes on a JMAP mail server (the CESARops Stalwart server at
//! `https://mail.cesarops.org`), read and written through this server. The page never talks to the
//! mail server and never sees a password.
//!
//!   GET  /api/mail/settings              {accounts: [{email, url}], notify, default_url}
//!   POST /api/mail/account               {email, password, url?}  sign-in is checked before saving
//!   POST /api/mail/account/remove        {email}
//!   POST /api/mail/notify                {on}
//!   GET  /api/mail/list?account=&mailbox=&limit=   {mailboxes, mailbox, emails}
//!   GET  /api/mail/message?account=&id=            the message as text; marks it read
//!   POST /api/mail/send                  {account, to, subject, text, cc?}
//!   GET  /api/mail/unread                {total, accounts: [{email, unread}]}
//!   GET  /api/mail/notices               new-mail notices not yet shown (EngineService posts them
//!                                        as phone notifications); reading them clears them
//!
//! Accounts are in `mail.json` in the app-private config folder (mode 0600); no route returns a
//! password and nothing logs one. A background task checks every account's inbox once a minute
//! while the phone is online and `notify` is on. The first check of an account only records what
//! is there, so adding an account does not announce old mail.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::webxdc_api::Runtime;
use crate::AppState;

pub const DEFAULT_URL: &str = "https://mail.cesarops.org";
const POLL_SECS: u64 = 60;
const MAX_NOTICES: usize = 20;
const USING: [&str; 3] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:ietf:params:jmap:submission"];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/mail/settings", get(settings_get))
        .route("/api/mail/account", post(account_add))
        .route("/api/mail/account/remove", post(account_remove))
        .route("/api/mail/notify", post(notify_set))
        .route("/api/mail/list", get(list))
        .route("/api/mail/message", get(message))
        .route("/api/mail/send", post(send))
        .route("/api/mail/unread", get(unread))
        .route("/api/mail/notices", get(notices))
}

fn fail(status: StatusCode, kind: &str, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "kind": kind, "error": msg.into()}))).into_response()
}

// ---- settings file ----

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub email: String,
    pub password: String,
    pub url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub accounts: Vec<Account>,
    pub notify: bool,
}

pub fn load(dir: &Path) -> Settings {
    let v: Value = std::fs::read_to_string(dir.join("mail.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let accounts = v["accounts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some(Account {
                        email: x["email"].as_str()?.to_string(),
                        password: x["password"].as_str()?.to_string(),
                        url: x["url"].as_str().unwrap_or(DEFAULT_URL).trim_end_matches('/').to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Settings { accounts, notify: v["notify"].as_bool().unwrap_or(true) }
}

fn save(dir: &Path, s: &Settings) -> std::io::Result<()> {
    let v = json!({
        "accounts": s.accounts.iter().map(|a| json!({"email": a.email, "password": a.password, "url": a.url})).collect::<Vec<_>>(),
        "notify": s.notify,
    });
    crate::buzz_api::write_private_pub(&dir.join("mail.json"), &serde_json::to_string_pretty(&v).unwrap_or_default())
}

fn find(dir: &Path, email: &str) -> Option<Account> {
    let s = load(dir);
    if email.is_empty() {
        return s.accounts.into_iter().next();
    }
    s.accounts.into_iter().find(|a| a.email.eq_ignore_ascii_case(email))
}

fn valid_email(e: &str) -> bool {
    let mut it = e.split('@');
    matches!((it.next(), it.next(), it.next()), (Some(l), Some(d), None) if !l.is_empty() && d.contains('.') && !d.ends_with('.'))
        && e.len() <= 120
        && e.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>' | '"' | ',' | ';'))
}

// ---- JMAP ----

#[derive(Clone)]
struct Session {
    api_url: String,
    account_id: String,
}

fn sessions() -> &'static Mutex<HashMap<String, Session>> {
    static S: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(6))
        .user_agent(concat!("NautiK9/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// What went wrong talking to the mail server, in words the page can show.
#[derive(Debug)]
pub struct MailError {
    pub kind: &'static str,
    pub msg: String,
}

fn err(kind: &'static str, msg: impl Into<String>) -> MailError {
    MailError { kind, msg: msg.into() }
}

impl MailError {
    fn response(self) -> Response {
        let status = match self.kind {
            "auth" => StatusCode::UNAUTHORIZED,
            "not_found" | "no_account" => StatusCode::NOT_FOUND,
            "bad_request" => StatusCode::BAD_REQUEST,
            "offline" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_GATEWAY,
        };
        fail(status, self.kind, self.msg)
    }
}

async fn session(a: &Account) -> Result<Session, MailError> {
    let key = format!("{}|{}", a.url, a.email.to_lowercase());
    if let Some(s) = sessions().lock().unwrap().get(&key).cloned() {
        return Ok(s);
    }
    let r = client()
        .get(format!("{}/jmap/session", a.url))
        .basic_auth(&a.email, Some(&a.password))
        .send()
        .await
        .map_err(|e| err("unreachable", format!("the mail server did not answer: {}", short(&e.to_string()))))?;
    if r.status() == StatusCode::UNAUTHORIZED || r.status() == StatusCode::FORBIDDEN {
        return Err(err("auth", "the mail server refused that address and password"));
    }
    if !r.status().is_success() {
        return Err(err("server", format!("the mail server answered HTTP {}", r.status().as_u16())));
    }
    let v: Value = r.json().await.map_err(|_| err("server", "the mail server's sign-in answer was not JSON"))?;
    let account_id = v["primaryAccounts"]["urn:ietf:params:jmap:mail"].as_str().ok_or_else(|| err("server", "this login has no mailbox"))?.to_string();
    // The server names its own public address; keep the host the user gave (it may be a tunnel).
    let api_url = match v["apiUrl"].as_str() {
        Some(u) if u.starts_with(&a.url) => u.to_string(),
        _ => format!("{}/jmap/", a.url),
    };
    let s = Session { api_url, account_id };
    sessions().lock().unwrap().insert(key, s.clone());
    Ok(s)
}

fn short(s: &str) -> String {
    s.chars().take(160).collect()
}

/// One JMAP request. `calls` are `[name, args]` pairs; `accountId` is filled in. Returns the
/// method responses in order.
async fn jmap(a: &Account, calls: Vec<(&str, Value)>) -> Result<Vec<Value>, MailError> {
    let s = session(a).await?;
    let method_calls: Vec<Value> = calls
        .into_iter()
        .enumerate()
        .map(|(i, (name, mut args))| {
            args["accountId"] = json!(s.account_id);
            json!([name, args, format!("c{i}")])
        })
        .collect();
    let r = client()
        .post(&s.api_url)
        .basic_auth(&a.email, Some(&a.password))
        .json(&json!({"using": USING, "methodCalls": method_calls}))
        .send()
        .await
        .map_err(|e| err("unreachable", format!("the mail server did not answer: {}", short(&e.to_string()))))?;
    if r.status() == StatusCode::UNAUTHORIZED {
        sessions().lock().unwrap().clear();
        return Err(err("auth", "the mail server refused the saved password; add the account again"));
    }
    if !r.status().is_success() {
        return Err(err("server", format!("the mail server answered HTTP {}", r.status().as_u16())));
    }
    let v: Value = r.json().await.map_err(|_| err("server", "the mail server's answer was not JSON"))?;
    let out: Vec<Value> = v["methodResponses"].as_array().cloned().unwrap_or_default();
    for m in &out {
        if m[0] == "error" {
            return Err(err("server", format!("the mail server reported: {}", m[1]["type"].as_str().unwrap_or("error"))));
        }
    }
    Ok(out.into_iter().map(|m| m[1].clone()).collect())
}

async fn mailboxes(a: &Account) -> Result<Vec<Value>, MailError> {
    let r = jmap(a, vec![("Mailbox/get", json!({"properties": ["name", "role", "totalEmails", "unreadEmails", "sortOrder"]}))]).await?;
    let mut list = r.first().and_then(|x| x["list"].as_array().cloned()).unwrap_or_default();
    // Inbox first, then the other named roles, then the rest by name.
    let rank = |m: &Value| match m["role"].as_str() {
        Some("inbox") => 0,
        Some("drafts") => 2,
        Some("sent") => 3,
        Some("archive") => 4,
        Some("junk") => 5,
        Some("trash") => 6,
        _ => 1,
    };
    list.sort_by(|x, y| rank(x).cmp(&rank(y)).then(x["name"].as_str().unwrap_or("").cmp(y["name"].as_str().unwrap_or(""))));
    Ok(list)
}

fn by_role<'a>(boxes: &'a [Value], role: &str) -> Option<&'a str> {
    boxes.iter().find(|m| m["role"] == role).and_then(|m| m["id"].as_str())
}

fn addr_text(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| match (x["name"].as_str().filter(|n| !n.is_empty() && Some(*n) != x["email"].as_str()), x["email"].as_str()) {
                    (Some(n), Some(e)) => format!("{n} <{e}>"),
                    (_, Some(e)) => e.to_string(),
                    _ => String::new(),
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn summary(e: &Value) -> Value {
    json!({
        "id": e["id"], "from": addr_text(&e["from"]), "to": addr_text(&e["to"]), "subject": e["subject"].as_str().unwrap_or("(no subject)"),
        "date": e["receivedAt"], "preview": e["preview"],
        "unread": !e["keywords"]["$seen"].as_bool().unwrap_or(false),
        "has_attachment": e["hasAttachment"].as_bool().unwrap_or(false),
    })
}

/// Very plain HTML to text, for a message that has no text part: tags out, common entities back.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let (mut in_tag, mut skip) = (false, false);
    let lower = html.to_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &lower[i..];
        if !in_tag && (rest.starts_with("<style") || rest.starts_with("<script")) {
            skip = true;
        }
        if skip && (rest.starts_with("</style>") || rest.starts_with("</script>")) {
            skip = false;
        }
        let c = html[i..].chars().next().unwrap_or(' ');
        if c == '<' {
            in_tag = true;
            if rest.starts_with("<br") || rest.starts_with("</p") || rest.starts_with("</div") || rest.starts_with("</tr") || rest.starts_with("</li") || rest.starts_with("</h") {
                out.push('\n');
            }
        } else if c == '>' {
            in_tag = false;
        } else if !in_tag && !skip {
            out.push(c);
        }
        i += c.len_utf8();
    }
    let out = out.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'");
    let mut lines: Vec<&str> = out.lines().map(str::trim).collect();
    lines.dedup_by(|a, b| a.is_empty() && b.is_empty());
    lines.join("\n").trim().to_string()
}

// ---- handlers ----

async fn settings_get(Extension(rt): Extension<Runtime>) -> Json<Value> {
    let s = load(&rt.config_dir);
    Json(json!({
        "accounts": s.accounts.iter().map(|a| json!({"email": a.email, "url": a.url})).collect::<Vec<_>>(),
        "notify": s.notify, "default_url": DEFAULT_URL,
    }))
}

async fn account_add(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let email = p["email"].as_str().unwrap_or("").trim().to_lowercase();
    let password = p["password"].as_str().unwrap_or("").to_string();
    let url = p["url"].as_str().map(str::trim).filter(|u| !u.is_empty()).unwrap_or(DEFAULT_URL).trim_end_matches('/').to_string();
    if !valid_email(&email) || password.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "give the mailbox address and its password");
    }
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() > 200 {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "the server address must be an http(s) URL");
    }
    let a = Account { email: email.clone(), password, url };
    sessions().lock().unwrap().clear();
    if let Err(e) = session(&a).await {
        return e.response();
    }
    let mut s = load(&rt.config_dir);
    s.accounts.retain(|x| !x.email.eq_ignore_ascii_case(&email));
    s.accounts.push(a);
    match save(&rt.config_dir, &s) {
        Ok(()) => Json(json!({"ok": true, "email": email})).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save the account: {e}")),
    }
}

async fn account_remove(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let email = p["email"].as_str().unwrap_or("").trim().to_lowercase();
    let mut s = load(&rt.config_dir);
    let n = s.accounts.len();
    s.accounts.retain(|x| !x.email.eq_ignore_ascii_case(&email));
    if s.accounts.len() == n {
        return fail(StatusCode::NOT_FOUND, "no_account", "no such account on this phone");
    }
    sessions().lock().unwrap().clear();
    match save(&rt.config_dir, &s) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save: {e}")),
    }
}

async fn notify_set(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let mut s = load(&rt.config_dir);
    s.notify = p["on"].as_bool().unwrap_or(true);
    match save(&rt.config_dir, &s) {
        Ok(()) => Json(json!({"ok": true, "notify": s.notify})).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save: {e}")),
    }
}

fn need_account(dir: &Path, q: &HashMap<String, String>) -> Result<Account, MailError> {
    if !nautik9_lemonade::is_online() {
        return Err(err("offline", "the phone is offline; mail needs a network"));
    }
    find(dir, q.get("account").map(String::as_str).unwrap_or("")).ok_or_else(|| err("no_account", "add a mail account first"))
}

async fn list(State(_st): State<AppState>, Extension(rt): Extension<Runtime>, Query(q): Query<HashMap<String, String>>) -> Response {
    let a = match need_account(&rt.config_dir, &q) {
        Ok(a) => a,
        Err(e) => return e.response(),
    };
    let boxes = match mailboxes(&a).await {
        Ok(b) => b,
        Err(e) => return e.response(),
    };
    let want = q.get("mailbox").map(String::as_str).unwrap_or("");
    let mailbox = if want.is_empty() { by_role(&boxes, "inbox").unwrap_or("").to_string() } else { want.to_string() };
    if mailbox.is_empty() || !boxes.iter().any(|m| m["id"] == mailbox.as_str()) {
        return fail(StatusCode::NOT_FOUND, "not_found", "no such folder");
    }
    let limit = q.get("limit").and_then(|l| l.parse::<u64>().ok()).unwrap_or(30).clamp(1, 100);
    let r = jmap(
        &a,
        vec![
            ("Email/query", json!({"filter": {"inMailbox": mailbox}, "sort": [{"property": "receivedAt", "isAscending": false}], "limit": limit})),
            ("Email/get", json!({"#ids": {"resultOf": "c0", "name": "Email/query", "path": "/ids"},
                "properties": ["from", "to", "subject", "receivedAt", "preview", "keywords", "hasAttachment"]})),
        ],
    )
    .await;
    match r {
        Ok(r) => {
            let emails: Vec<Value> = r.get(1).and_then(|x| x["list"].as_array()).map(|l| l.iter().map(summary).collect()).unwrap_or_default();
            let boxes: Vec<Value> = boxes.iter().map(|m| json!({"id": m["id"], "name": m["name"], "role": m["role"], "total": m["totalEmails"], "unread": m["unreadEmails"]})).collect();
            Json(json!({"ok": true, "account": a.email, "mailbox": mailbox, "mailboxes": boxes, "emails": emails})).into_response()
        }
        Err(e) => e.response(),
    }
}

async fn message(Extension(rt): Extension<Runtime>, Query(q): Query<HashMap<String, String>>) -> Response {
    let a = match need_account(&rt.config_dir, &q) {
        Ok(a) => a,
        Err(e) => return e.response(),
    };
    let Some(id) = q.get("id").filter(|i| !i.is_empty() && i.len() < 200) else { return fail(StatusCode::BAD_REQUEST, "bad_request", "which message?") };
    let r = jmap(
        &a,
        vec![("Email/get", json!({"ids": [id], "fetchTextBodyValues": true, "fetchHTMLBodyValues": true, "maxBodyValueBytes": 400_000,
            "properties": ["from", "to", "cc", "replyTo", "subject", "receivedAt", "keywords", "textBody", "htmlBody", "bodyValues", "attachments", "messageId"]}))],
    )
    .await;
    let e = match r {
        Ok(r) => match r.first().and_then(|x| x["list"].as_array()).and_then(|l| l.first().cloned()) {
            Some(e) => e,
            None => return fail(StatusCode::NOT_FOUND, "not_found", "that message is gone"),
        },
        Err(e) => return e.response(),
    };
    let part_text = |parts: &Value| -> String {
        parts.as_array().map(|ps| ps.iter().filter_map(|p| e["bodyValues"][p["partId"].as_str()?]["value"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default()
    };
    let mut text = part_text(&e["textBody"]);
    let is_html = e["textBody"].as_array().and_then(|p| p.first()).map(|p| p["type"] == "text/html").unwrap_or(false);
    if text.trim().is_empty() || is_html {
        let h = if is_html { text.clone() } else { part_text(&e["htmlBody"]) };
        if !h.trim().is_empty() {
            text = html_to_text(&h);
        }
    }
    let attachments: Vec<Value> = e["attachments"].as_array().map(|a| a.iter().map(|x| json!({"name": x["name"], "type": x["type"], "size": x["size"]})).collect()).unwrap_or_default();
    // Opening a message marks it read; a failure here does not hide the message.
    if !e["keywords"]["$seen"].as_bool().unwrap_or(false) {
        let mut upd = serde_json::Map::new();
        upd.insert(id.clone(), json!({"keywords/$seen": true}));
        let _ = jmap(&a, vec![("Email/set", json!({"update": upd}))]).await;
    }
    Json(json!({"ok": true, "id": id, "from": addr_text(&e["from"]), "to": addr_text(&e["to"]), "cc": addr_text(&e["cc"]),
        "reply_to": addr_text(if e["replyTo"].is_array() { &e["replyTo"] } else { &e["from"] }),
        "subject": e["subject"].as_str().unwrap_or("(no subject)"), "date": e["receivedAt"], "text": text, "attachments": attachments}))
    .into_response()
}

fn parse_recipients(s: &str) -> Option<Vec<Value>> {
    let out: Vec<Value> = s
        .split([',', ';'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(|x| {
            // "Name <a@b>" or "a@b"
            let email = x.rsplit_once('<').map(|(_, e)| e.trim_end_matches('>').trim()).unwrap_or(x);
            valid_email(email).then(|| json!({"email": email}))
        })
        .collect::<Option<Vec<_>>>()?;
    (!out.is_empty()).then_some(out)
}

async fn send(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    if !nautik9_lemonade::is_online() {
        return err("offline", "the phone is offline; the message was not sent").response();
    }
    let Some(a) = find(&rt.config_dir, p["account"].as_str().unwrap_or("")) else { return err("no_account", "add a mail account first").response() };
    let Some(to) = parse_recipients(p["to"].as_str().unwrap_or("")) else { return fail(StatusCode::BAD_REQUEST, "bad_request", "the To line needs at least one valid address") };
    let cc = match p["cc"].as_str().map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => match parse_recipients(c) {
            Some(v) => v,
            None => return fail(StatusCode::BAD_REQUEST, "bad_request", "the Cc line has an address that is not valid"),
        },
        None => vec![],
    };
    let subject: String = p["subject"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(300).collect();
    let text = p["text"].as_str().unwrap_or("").to_string();
    if text.trim().is_empty() && subject.trim().is_empty() {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "write something first");
    }
    let (boxes, ident) = match (mailboxes(&a).await, jmap(&a, vec![("Identity/get", json!({}))]).await) {
        (Ok(b), Ok(i)) => (b, i),
        (Err(e), _) | (_, Err(e)) => return e.response(),
    };
    let ids = ident.first().and_then(|x| x["list"].as_array().cloned()).unwrap_or_default();
    let Some(identity) = ids.iter().find(|i| i["email"].as_str().map(|e| e.eq_ignore_ascii_case(&a.email)).unwrap_or(false)).or_else(|| ids.first()) else {
        return err("server", "this mailbox has no sending identity on the server").response();
    };
    let (Some(drafts), sent) = (by_role(&boxes, "drafts").or_else(|| by_role(&boxes, "inbox")), by_role(&boxes, "sent")) else {
        return err("server", "this mailbox has no Drafts or Inbox folder").response();
    };
    let mut email = json!({
        "mailboxIds": {drafts: true}, "keywords": {"$draft": true, "$seen": true},
        "from": [{"email": identity["email"], "name": identity["name"]}], "to": to, "subject": subject,
        "bodyValues": {"b": {"value": text}}, "textBody": [{"partId": "b", "type": "text/plain"}],
    });
    if !cc.is_empty() {
        email["cc"] = json!(cc);
    }
    // After a successful submission the message leaves Drafts for Sent (when there is one).
    let mut after = json!({"keywords/$draft": null});
    if let Some(sent) = sent {
        after[format!("mailboxIds/{drafts}")] = Value::Null;
        after[format!("mailboxIds/{sent}")] = json!(true);
    }
    let r = jmap(
        &a,
        vec![
            ("Email/set", json!({"create": {"m": email}})),
            ("EmailSubmission/set", json!({"create": {"s": {"emailId": "#m", "identityId": identity["id"]}}, "onSuccessUpdateEmail": {"#s": after}})),
        ],
    )
    .await;
    match r {
        Ok(r) => {
            if let Some(why) = r.first().and_then(|x| x["notCreated"]["m"]["description"].as_str().or(x["notCreated"]["m"]["type"].as_str())) {
                return err("server", format!("the server did not accept the message: {why}")).response();
            }
            if let Some(why) = r.get(1).and_then(|x| x["notCreated"]["s"]["description"].as_str().or(x["notCreated"]["s"]["type"].as_str())) {
                return err("server", format!("the server did not send the message: {why}")).response();
            }
            Json(json!({"ok": true, "from": identity["email"]})).into_response()
        }
        Err(e) => e.response(),
    }
}

async fn unread_of(a: &Account) -> Result<u64, MailError> {
    let boxes = mailboxes(a).await?;
    Ok(boxes.iter().find(|m| m["role"] == "inbox").and_then(|m| m["unreadEmails"].as_u64()).unwrap_or(0))
}

async fn unread(Extension(rt): Extension<Runtime>) -> Json<Value> {
    let s = load(&rt.config_dir);
    let mut accounts = vec![];
    let mut total = 0;
    if nautik9_lemonade::is_online() {
        for a in &s.accounts {
            match unread_of(a).await {
                Ok(n) => {
                    total += n;
                    accounts.push(json!({"email": a.email, "unread": n}));
                }
                Err(e) => accounts.push(json!({"email": a.email, "error": e.msg})),
            }
        }
    }
    Json(json!({"total": total, "accounts": accounts, "configured": !s.accounts.is_empty()}))
}

// ---- new-mail notices ----

fn queue() -> &'static Mutex<VecDeque<Value>> {
    static Q: OnceLock<Mutex<VecDeque<Value>>> = OnceLock::new();
    Q.get_or_init(Default::default)
}

async fn notices() -> Json<Value> {
    let out: Vec<Value> = queue().lock().unwrap().drain(..).collect();
    Json(json!({"notices": out}))
}

/// Ids already announced (or present when the account was first checked), per account.
fn load_known(dir: &Path) -> BTreeMap<String, Vec<String>> {
    std::fs::read_to_string(dir.join("mail_seen.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Which of `unseen` (newest first) are new for this account, and the list to remember.
/// `known` = None means the account has never been checked: nothing is announced.
pub fn new_ids(known: Option<&Vec<String>>, unseen: &[String]) -> (Vec<String>, Vec<String>) {
    let fresh: Vec<String> = match known {
        Some(k) => unseen.iter().filter(|id| !k.contains(id)).cloned().collect(),
        None => vec![],
    };
    let mut keep: Vec<String> = unseen.to_vec();
    if let Some(k) = known {
        for id in k {
            if keep.len() >= 200 {
                break;
            }
            if !keep.contains(id) {
                keep.push(id.clone());
            }
        }
    }
    (fresh, keep)
}

async fn check_account(dir: &Path, a: &Account) -> Result<usize, MailError> {
    let boxes = mailboxes(a).await?;
    let Some(inbox) = by_role(&boxes, "inbox") else { return Ok(0) };
    let r = jmap(
        a,
        vec![
            ("Email/query", json!({"filter": {"inMailbox": inbox, "notKeyword": "$seen"}, "sort": [{"property": "receivedAt", "isAscending": false}], "limit": 25})),
            ("Email/get", json!({"#ids": {"resultOf": "c0", "name": "Email/query", "path": "/ids"}, "properties": ["from", "subject", "receivedAt", "preview"]})),
        ],
    )
    .await?;
    let ids: Vec<String> = r.first().and_then(|x| x["ids"].as_array()).map(|a| a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let mut known = load_known(dir);
    let key = a.email.to_lowercase();
    let (fresh, keep) = new_ids(known.get(&key), &ids);
    let emails = r.get(1).and_then(|x| x["list"].as_array().cloned()).unwrap_or_default();
    {
        let mut q = queue().lock().unwrap();
        for id in &fresh {
            if let Some(e) = emails.iter().find(|e| e["id"] == id.as_str()) {
                q.push_back(json!({"account": a.email, "id": id, "from": addr_text(&e["from"]), "subject": e["subject"].as_str().unwrap_or("(no subject)"), "preview": e["preview"]}));
            }
        }
        while q.len() > MAX_NOTICES {
            q.pop_front();
        }
    }
    known.insert(key, keep);
    let _ = crate::buzz_api::write_private_pub(&dir.join("mail_seen.json"), &serde_json::to_string(&known).unwrap_or_default());
    Ok(fresh.len())
}

/// Checks every account's inbox once a minute while the phone is online and notices are on.
pub fn spawn_poller(config_dir: PathBuf) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let s = load(&config_dir);
            if s.notify && nautik9_lemonade::is_online() {
                for a in &s.accounts {
                    if let Err(e) = check_account(&config_dir, a).await {
                        eprintln!("mail check for {}: {} ({})", a.email, e.msg, e.kind);
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_private_file() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load(d.path()), Settings { accounts: vec![], notify: true });
        let s = Settings { accounts: vec![Account { email: "a@b.org".into(), password: "pw".into(), url: DEFAULT_URL.into() }], notify: false };
        save(d.path(), &s).unwrap();
        assert_eq!(load(d.path()), s);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.path().join("mail.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(find(d.path(), "A@B.ORG").unwrap().email, "a@b.org");
        assert_eq!(find(d.path(), "").unwrap().email, "a@b.org");
        assert!(find(d.path(), "x@y.org").is_none());
    }

    #[test]
    fn addresses() {
        assert!(valid_email("thom@cesarops.com"));
        for bad in ["thom", "thom@", "@cesarops.com", "a@b", "a b@c.org", "a@b.org,c@d.org", "<a@b.org>"] {
            assert!(!valid_email(bad), "{bad}");
        }
        let r = parse_recipients("Brendon <b@example.org>; c@example.org").unwrap();
        assert_eq!(r, vec![json!({"email": "b@example.org"}), json!({"email": "c@example.org"})]);
        assert!(parse_recipients("b@example.org, nope").is_none());
        assert!(parse_recipients("  ").is_none());
    }

    #[test]
    fn first_check_announces_nothing_then_only_new_mail() {
        let unseen = vec!["m3".to_string(), "m2".to_string(), "m1".to_string()];
        let (fresh, keep) = new_ids(None, &unseen);
        assert!(fresh.is_empty());
        assert_eq!(keep, unseen);
        let (fresh, keep) = new_ids(Some(&keep), &["m4".to_string(), "m3".to_string()]);
        assert_eq!(fresh, vec!["m4".to_string()]);
        // read mail (m1, m2) is still remembered, so marking it unread again does not re-announce it
        assert_eq!(keep, vec!["m4", "m3", "m2", "m1"]);
        let (fresh, _) = new_ids(Some(&keep), &["m2".to_string()]);
        assert!(fresh.is_empty());
    }

    #[test]
    fn html_becomes_readable_text() {
        let t = html_to_text("<html><head><style>p{color:red}</style></head><body><p>Hello &amp; welcome</p><div>Line two<br>three</div><script>x()</script></body></html>");
        assert_eq!(t, "Hello & welcome\nLine two\nthree");
    }

    #[test]
    fn summary_reads_flags() {
        let e = json!({"id": "m1", "from": [{"name": "Brendon", "email": "b@example.org"}], "subject": null, "keywords": {"$seen": true}, "hasAttachment": true});
        let s = summary(&e);
        assert_eq!(s["from"], "Brendon <b@example.org>");
        assert_eq!(s["subject"], "(no subject)");
        assert_eq!(s["unread"], false);
        assert_eq!(s["has_attachment"], true);
    }
}
