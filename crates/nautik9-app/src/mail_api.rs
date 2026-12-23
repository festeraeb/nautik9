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
//! Sign in once with the operator's mailbox; the mail server shares the other mailboxes with that
//! login (JMAP shared accounts), so every mailbox is listed without a password per mailbox. The
//! password is sealed (AES-256-GCM) with a key the Java side keeps in the Android Keystore and hands
//! to this process in `NAUTIK9_VAULT_KEY`; without that key (desktop, tests) it is stored as before.
//!
//!   GET  /api/mail/unified?view=&limit=  one merged inbox over every mailbox, with the sorter's flags
//!   POST /api/mail/flag                  {account, id, action: not_spam|spam}   feeds the sorter's log
//!   POST /api/mail/notify                {on?, account?, mode?: all|important|none}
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
const MAX_CALLS: usize = 16;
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
        .route("/api/mail/unified", get(unified))
        .route("/api/mail/flag", post(flag))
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
    /// Set for a mailbox the login only has shared access to: the JMAP account id to use, and `email` is that mailbox.
    pub account_id: Option<String>,
    /// For a shared mailbox, the stored login it is reached through.
    pub login: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub accounts: Vec<Account>,
    pub notify: bool,
    /// Per mailbox: "all", "important" (default) or "none".
    pub modes: BTreeMap<String, String>,
}

pub const MODES: [&str; 3] = ["all", "important", "none"];

// ---- sealing the saved password ----

fn vault_key() -> Option<[u8; 32]> {
    let hex = std::env::var("NAUTIK9_VAULT_KEY").ok()?;
    if hex.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for i in 0..32 {
        k[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(k)
}

fn seal_with(key: &[u8; 32], plain: &str) -> Option<String> {
    use base64::Engine;
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    use ring::rand::{SecureRandom, SystemRandom};
    let k = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
    let mut nonce = [0u8; 12];
    SystemRandom::new().fill(&mut nonce).ok()?;
    let mut buf = plain.as_bytes().to_vec();
    k.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut buf).ok()?;
    let mut out = nonce.to_vec();
    out.extend(buf);
    Some(format!("enc1:{}", base64::engine::general_purpose::STANDARD.encode(out)))
}

fn unseal_with(key: &[u8; 32], text: &str) -> Option<String> {
    use base64::Engine;
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    let raw = base64::engine::general_purpose::STANDARD.decode(text.strip_prefix("enc1:")?).ok()?;
    if raw.len() < 12 + 16 {
        return None;
    }
    let (n, ct) = raw.split_at(12);
    let k = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
    let mut buf = ct.to_vec();
    let plain = k.open_in_place(Nonce::try_assume_unique_for_key(n).ok()?, Aad::empty(), &mut buf).ok()?;
    String::from_utf8(plain.to_vec()).ok()
}

/// What goes in mail.json for this password: sealed when the app gave us a key.
fn seal(plain: &str) -> String {
    vault_key().and_then(|k| seal_with(&k, plain)).unwrap_or_else(|| plain.to_string())
}

/// The password from a stored value (sealed or, from older builds, plain). None if sealed and the key is missing or wrong.
fn unseal(stored: &str) -> Option<String> {
    if stored.starts_with("enc1:") {
        vault_key().and_then(|k| unseal_with(&k, stored))
    } else {
        Some(stored.to_string())
    }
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
                        password: unseal(x["password"].as_str()?)?,
                        url: x["url"].as_str().unwrap_or(DEFAULT_URL).trim_end_matches('/').to_string(),
                        account_id: None,
                        login: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let modes = v["modes"].as_object().map(|m| m.iter().filter_map(|(k, x)| Some((k.clone(), x.as_str()?.to_string()))).collect()).unwrap_or_default();
    Settings { accounts, notify: v["notify"].as_bool().unwrap_or(true), modes }
}

fn save(dir: &Path, s: &Settings) -> std::io::Result<()> {
    let v = json!({
        "accounts": s.accounts.iter().map(|a| json!({"email": a.email, "password": seal(&a.password), "url": a.url})).collect::<Vec<_>>(),
        "notify": s.notify,
        "modes": s.modes,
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

/// The mailbox to act on: a stored login, or a mailbox shared with one of them.
async fn resolve(dir: &Path, email: &str) -> Result<Account, MailError> {
    if let Some(a) = find(dir, email) {
        return Ok(a);
    }
    for login in load(dir).accounts {
        let s = session(&login).await?;
        if let Some((id, name, _)) = s.accounts.iter().find(|(_, n, personal)| !personal && n.eq_ignore_ascii_case(email)) {
            return Ok(Account { email: name.clone(), password: login.password.clone(), url: login.url.clone(), account_id: Some(id.clone()), login: Some(login.email.clone()) });
        }
    }
    Err(err("no_account", "no such mailbox on this phone"))
}

/// Every mailbox reachable from the stored logins, each login's own first. Logins that do not answer are skipped.
async fn all_mailboxes(dir: &Path) -> Vec<Account> {
    let mut out: Vec<Account> = vec![];
    for login in load(dir).accounts {
        let Ok(s) = session(&login).await else { continue };
        if !out.iter().any(|x| x.email.eq_ignore_ascii_case(&login.email)) {
            out.push(login.clone());
        }
        let mut shared: Vec<&(String, String, bool)> = s.accounts.iter().filter(|(_, n, personal)| !personal && !n.eq_ignore_ascii_case(&login.email)).collect();
        shared.sort_by(|a, b| a.1.cmp(&b.1));
        for (id, name, _) in shared {
            if !out.iter().any(|x| x.email.eq_ignore_ascii_case(name)) {
                out.push(Account { email: name.clone(), password: login.password.clone(), url: login.url.clone(), account_id: Some(id.clone()), login: Some(login.email.clone()) });
            }
        }
    }
    out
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
    /// Every account the login can see: (JMAP id, name, is its own mailbox).
    accounts: Vec<(String, String, bool)>,
}

impl Account {
    /// The name the server knows this login by (a shared mailbox is reached through its login).
    fn auth_user(&self) -> &str {
        self.login.as_deref().unwrap_or(&self.email)
    }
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
    let key = format!("{}|{}", a.url, a.auth_user().to_lowercase());
    if let Some(s) = sessions().lock().unwrap().get(&key).cloned() {
        return Ok(s);
    }
    let r = client()
        .get(format!("{}/jmap/session", a.url))
        .basic_auth(a.auth_user(), Some(&a.password))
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
    let accounts = v["accounts"]
        .as_object()
        .map(|m| m.iter().filter_map(|(id, x)| Some((id.clone(), x["name"].as_str()?.to_lowercase(), x["isPersonal"].as_bool().unwrap_or(false)))).collect())
        .unwrap_or_default();
    let s = Session { api_url, account_id, accounts };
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
            if args.get("accountId").is_none() {
                args["accountId"] = json!(a.account_id.clone().unwrap_or_else(|| s.account_id.clone()));
            }
            json!([name, args, format!("c{i}")])
        })
        .collect();
    // The server allows 16 calls per request: send in chunks. Call ids are global (c0, c1, ...) and a
    // back-referencing pair always starts at an even index, so a pair never straddles two chunks.
    let mut out: Vec<Value> = vec![];
    for chunk in method_calls.chunks(MAX_CALLS) {
        let r = client()
            .post(&s.api_url)
            .basic_auth(a.auth_user(), Some(&a.password))
            .json(&json!({"using": USING, "methodCalls": chunk}))
            .send()
            .await
            .map_err(|e| err("unreachable", format!("the mail server did not answer: {}", short(&e.to_string()))))?;
        if r.status() == StatusCode::UNAUTHORIZED {
            sessions().lock().unwrap().clear();
            return Err(err("auth", "the mail server refused the saved password; sign in again"));
        }
        if !r.status().is_success() {
            return Err(err("server", format!("the mail server answered HTTP {}", r.status().as_u16())));
        }
        let v: Value = r.json().await.map_err(|_| err("server", "the mail server's answer was not JSON"))?;
        for m in v["methodResponses"].as_array().cloned().unwrap_or_default() {
            if m[0] == "error" {
                return Err(err("server", format!("the mail server reported: {}", m[1]["type"].as_str().unwrap_or("error"))));
            }
            out.push(m[1].clone());
        }
    }
    Ok(out)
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

fn kw(e: &Value, k: &str) -> bool {
    e["keywords"][k].as_bool().unwrap_or(false)
}

/// The sorter's class for a message (the `nk9-class-*` keyword), if it has looked at it.
fn sorter_class(e: &Value) -> Value {
    e["keywords"].as_object().and_then(|m| m.keys().find_map(|k| k.strip_prefix("nk9-class-"))).map(|c| json!(c)).unwrap_or(Value::Null)
}

/// One plain line of what the sorter decided, for the reader.
fn flags_line(e: &Value) -> String {
    let mut p: Vec<String> = vec![];
    if let Some(c) = sorter_class(e).as_str() {
        p.push(format!("sorter: {c}"));
    }
    if kw(e, "needs-reply") {
        p.push(if kw(e, "$answered") { "reply sent".into() } else { "needs a reply".into() });
    }
    if kw(e, "important") {
        p.push("important".into());
    }
    p.join(", ")
}

fn summary(e: &Value) -> Value {
    json!({
        "id": e["id"], "from": addr_text(&e["from"]), "to": addr_text(&e["to"]), "subject": e["subject"].as_str().unwrap_or("(no subject)"),
        "date": e["receivedAt"], "preview": e["preview"],
        "unread": !e["keywords"]["$seen"].as_bool().unwrap_or(false),
        "has_attachment": e["hasAttachment"].as_bool().unwrap_or(false),
        "needs_reply": kw(e, "needs-reply") && !kw(e, "$answered"),
        "important": kw(e, "important"),
        "junk": kw(e, "$junk"),
        "answered": kw(e, "$answered"),
        "class": sorter_class(e),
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
    let boxes: Vec<Account> = if nautik9_lemonade::is_online() { all_mailboxes(&rt.config_dir).await } else { s.accounts.clone() };
    let mailboxes: Vec<Value> = boxes
        .iter()
        .map(|a| json!({"email": a.email, "shared": a.account_id.is_some(), "mode": s.modes.get(&a.email.to_lowercase()).map(String::as_str).unwrap_or("important")}))
        .collect();
    Json(json!({
        "accounts": s.accounts.iter().map(|a| json!({"email": a.email, "url": a.url})).collect::<Vec<_>>(),
        "mailboxes": mailboxes, "sealed": vault_key().is_some(),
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
    let a = Account { email: email.clone(), password, url, account_id: None, login: None };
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
    if let Some(on) = p["on"].as_bool() {
        s.notify = on;
    }
    if let (Some(acct), Some(mode)) = (p["account"].as_str(), p["mode"].as_str()) {
        if !MODES.contains(&mode) || !valid_email(acct) {
            return fail(StatusCode::BAD_REQUEST, "bad_request", "mode is all, important or none");
        }
        s.modes.insert(acct.to_lowercase(), mode.to_string());
    }
    match save(&rt.config_dir, &s) {
        Ok(()) => Json(json!({"ok": true, "notify": s.notify, "modes": s.modes})).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("could not save: {e}")),
    }
}

async fn need_account(dir: &Path, q: &HashMap<String, String>) -> Result<Account, MailError> {
    if !nautik9_lemonade::is_online() {
        return Err(err("offline", "the phone is offline; mail needs a network"));
    }
    if load(dir).accounts.is_empty() {
        return Err(err("no_account", "add a mail account first"));
    }
    resolve(dir, q.get("account").map(String::as_str).unwrap_or("")).await
}

async fn list(State(_st): State<AppState>, Extension(rt): Extension<Runtime>, Query(q): Query<HashMap<String, String>>) -> Response {
    let a = match need_account(&rt.config_dir, &q).await {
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
    let a = match need_account(&rt.config_dir, &q).await {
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
        "subject": e["subject"].as_str().unwrap_or("(no subject)"), "date": e["receivedAt"], "text": text, "attachments": attachments,
        "junk": kw(&e, "$junk"), "flags": flags_line(&e)}))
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
    let a = match resolve(&rt.config_dir, p["account"].as_str().unwrap_or("")).await {
        Ok(a) => a,
        Err(e) => return e.response(),
    };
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
    if a.account_id.is_some() {
        return send_as_shared(&a, to, cc, subject, text).await;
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

/// A shared mailbox cannot be submitted from by anyone but its owner, so the draft goes into that
/// mailbox's Drafts with the keyword `nk9-send`; the sorter on the mail server submits it as the
/// mailbox itself (from that address) and files it in Sent. We wait a little for that to happen.
async fn send_as_shared(a: &Account, to: Vec<Value>, cc: Vec<Value>, subject: String, text: String) -> Response {
    let boxes = match mailboxes(a).await {
        Ok(b) => b,
        Err(e) => return e.response(),
    };
    let Some(drafts) = by_role(&boxes, "drafts") else { return err("server", "this mailbox has no Drafts folder").response() };
    let mut email = json!({
        "mailboxIds": {drafts: true}, "keywords": {"$draft": true, "$seen": true, "nk9-send": true},
        "from": [{"email": a.email}], "to": to, "subject": subject,
        "bodyValues": {"b": {"value": text}}, "textBody": [{"partId": "b", "type": "text/plain"}],
    });
    if !cc.is_empty() {
        email["cc"] = json!(cc);
    }
    let r = match jmap(a, vec![("Email/set", json!({"create": {"m": email}}))]).await {
        Ok(r) => r,
        Err(e) => return e.response(),
    };
    if let Some(why) = r.first().and_then(|x| x["notCreated"]["m"]["description"].as_str().or(x["notCreated"]["m"]["type"].as_str())) {
        return err("server", format!("the server did not accept the message: {why}")).response();
    }
    let Some(id) = r.first().and_then(|x| x["created"]["m"]["id"].as_str()).map(str::to_string) else { return err("server", "the server did not say where it saved the message").response() };
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Ok(g) = jmap(a, vec![("Email/get", json!({"ids": [id], "properties": ["keywords"]}))]).await else { continue };
        let e = g.first().and_then(|x| x["list"].as_array()).and_then(|l| l.first()).cloned().unwrap_or(Value::Null);
        if kw(&e, "nk9-send-failed") {
            return err("server", "the mail server refused to send it from this mailbox").response();
        }
        if kw(&e, "nk9-sent") {
            return Json(json!({"ok": true, "from": a.email, "queued": false})).into_response();
        }
    }
    Json(json!({"ok": true, "from": a.email, "queued": true})).into_response()
}

// ---- mailbox ids by role, kept per JMAP account ----

#[derive(Clone, Default)]
struct RoleIds {
    inbox: Option<String>,
    junk: Option<String>,
}

fn role_cache() -> &'static Mutex<HashMap<String, RoleIds>> {
    static C: OnceLock<Mutex<HashMap<String, RoleIds>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Inbox and Junk ids of every mailbox, one JMAP request per login.
async fn role_ids(dir: &Path, boxes: &[Account]) -> HashMap<String, RoleIds> {
    let missing: Vec<&Account> = boxes.iter().filter(|b| !role_cache().lock().unwrap().contains_key(&b.email)).collect();
    if let Some(first) = missing.first() {
        let login = Account { account_id: None, ..(*first).clone() };
        let _ = dir;
        let calls: Vec<(&str, Value)> = missing.iter().map(|b| ("Mailbox/get", json!({"accountId": session_id_of(b), "properties": ["role"]}))).collect();
        if let Ok(r) = jmap(&login, calls).await {
            for (b, m) in missing.iter().zip(r.iter()) {
                let list = m["list"].as_array().cloned().unwrap_or_default();
                let by = |role: &str| list.iter().find(|x| x["role"] == role).and_then(|x| x["id"].as_str()).map(str::to_string);
                role_cache().lock().unwrap().insert(b.email.clone(), RoleIds { inbox: by("inbox"), junk: by("junk") });
            }
        }
    }
    let c = role_cache().lock().unwrap();
    boxes.iter().filter_map(|b| c.get(&b.email).map(|r| (b.email.clone(), r.clone()))).collect()
}

/// The JMAP account id of a mailbox (its own login's primary account when not shared).
fn session_id_of(b: &Account) -> String {
    b.account_id.clone().or_else(|| {
        let key = format!("{}|{}", b.url, b.auth_user().to_lowercase());
        sessions().lock().unwrap().get(&key).map(|s| s.account_id.clone())
    }).unwrap_or_default()
}

fn view_filter(view: &str, ids: &RoleIds) -> Option<Value> {
    let inbox = ids.inbox.clone()?;
    Some(match view {
        "spam" => json!({"inMailbox": ids.junk.clone()?}),
        "needs-reply" => json!({"operator": "AND", "conditions": [{"inMailbox": inbox}, {"hasKeyword": "needs-reply"}, {"notKeyword": "$answered"}, {"notKeyword": "$junk"}]}),
        "important" => json!({"operator": "AND", "conditions": [{"inMailbox": inbox}, {"hasKeyword": "important"}, {"notKeyword": "$junk"}]}),
        _ => json!({"operator": "AND", "conditions": [{"inMailbox": inbox}, {"notKeyword": "$junk"}]}),
    })
}

/// One merged list over every mailbox (newest first) with the sorter's flags.
async fn unified(Extension(rt): Extension<Runtime>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !nautik9_lemonade::is_online() {
        return err("offline", "the phone is offline; mail needs a network").response();
    }
    let dir = &rt.config_dir;
    if load(dir).accounts.is_empty() {
        return err("no_account", "add a mail account first").response();
    }
    let view = q.get("view").map(String::as_str).unwrap_or("all");
    let limit = q.get("limit").and_then(|l| l.parse::<u64>().ok()).unwrap_or(40).clamp(1, 100);
    let boxes = all_mailboxes(dir).await;
    let ids = role_ids(dir, &boxes).await;
    let mut emails: Vec<Value> = vec![];
    let mut errors = 0;
    let mut logins: Vec<String> = boxes.iter().map(|b| b.auth_user().to_lowercase()).collect();
    logins.dedup();
    for login in logins {
        let mine: Vec<&Account> = boxes.iter().filter(|b| b.auth_user().eq_ignore_ascii_case(&login)).collect();
        let mut calls: Vec<(&str, Value)> = vec![];
        let mut order: Vec<&Account> = vec![];
        for b in &mine {
            let Some(f) = ids.get(&b.email).and_then(|r| view_filter(view, r)) else { continue };
            let n = calls.len();
            let aid = session_id_of(b);
            calls.push(("Email/query", json!({"accountId": aid, "filter": f, "sort": [{"property": "receivedAt", "isAscending": false}], "limit": limit})));
            calls.push(("Email/get", json!({"accountId": aid, "#ids": {"resultOf": format!("c{n}"), "name": "Email/query", "path": "/ids"}, "properties": ["from", "to", "subject", "receivedAt", "preview", "keywords", "hasAttachment"]})));
            order.push(b);
        }
        let Some(first) = mine.first() else { continue };
        let login_acct = Account { account_id: None, login: None, ..(*first).clone() };
        let login_acct = Account { email: first.auth_user().to_string(), ..login_acct };
        match jmap(&login_acct, calls).await {
            Ok(r) => {
                for (k, b) in order.iter().enumerate() {
                    for e in r.get(2 * k + 1).and_then(|x| x["list"].as_array()).into_iter().flatten() {
                        let mut s = summary(e);
                        s["account"] = json!(b.email);
                        emails.push(s);
                    }
                }
            }
            Err(_) => errors += 1,
        }
    }
    emails.sort_by(|a, b| b["date"].as_str().unwrap_or("").cmp(a["date"].as_str().unwrap_or("")));
    emails.truncate(limit as usize);
    Json(json!({"ok": true, "view": view, "mailboxes": boxes.len(), "emails": emails, "errors": errors})).into_response()
}

/// "Not spam" / "this is spam" from the page. The keywords and the move are what the sorter's log
/// picks up as a correction (and the nightly purge never touches a $notjunk message).
async fn flag(Extension(rt): Extension<Runtime>, Json(p): Json<Value>) -> Response {
    let mut q = HashMap::new();
    q.insert("account".to_string(), p["account"].as_str().unwrap_or("").to_string());
    let a = match need_account(&rt.config_dir, &q).await {
        Ok(a) => a,
        Err(e) => return e.response(),
    };
    let Some(id) = p["id"].as_str().filter(|i| !i.is_empty() && i.len() < 200) else { return fail(StatusCode::BAD_REQUEST, "bad_request", "which message?") };
    let action = p["action"].as_str().unwrap_or("");
    if action != "not_spam" && action != "spam" {
        return fail(StatusCode::BAD_REQUEST, "bad_request", "action is not_spam or spam");
    }
    let boxes = match mailboxes(&a).await {
        Ok(b) => b,
        Err(e) => return e.response(),
    };
    let (Some(inbox), Some(junk)) = (by_role(&boxes, "inbox"), by_role(&boxes, "junk")) else { return err("server", "this mailbox has no Inbox or Junk folder").response() };
    let mut patch = serde_json::Map::new();
    if action == "not_spam" {
        patch.insert("keywords/$notjunk".into(), json!(true));
        patch.insert("keywords/$junk".into(), Value::Null);
        patch.insert(format!("mailboxIds/{junk}"), Value::Null);
        patch.insert(format!("mailboxIds/{inbox}"), json!(true));
    } else {
        patch.insert("keywords/$junk".into(), json!(true));
        patch.insert("keywords/$notjunk".into(), Value::Null);
        patch.insert("keywords/nk9-user-junk".into(), json!(true));
        patch.insert(format!("mailboxIds/{inbox}"), Value::Null);
        patch.insert(format!("mailboxIds/{junk}"), json!(true));
    }
    let mut upd = serde_json::Map::new();
    upd.insert(id.to_string(), Value::Object(patch));
    match jmap(&a, vec![("Email/set", json!({"update": upd}))]).await {
        Ok(r) => {
            if r.first().and_then(|x| x["updated"].as_object()).map(|o| o.contains_key(id)).unwrap_or(false) {
                Json(json!({"ok": true, "action": action})).into_response()
            } else {
                err("server", "the server did not accept the change").response()
            }
        }
        Err(e) => e.response(),
    }
}

/// Unread mail the sorter flagged (important or needs a reply), per mailbox, so the badge means something.
async fn unread(Extension(rt): Extension<Runtime>) -> Json<Value> {
    let s = load(&rt.config_dir);
    let mut accounts = vec![];
    let mut total = 0;
    if nautik9_lemonade::is_online() && !s.accounts.is_empty() {
        let boxes = all_mailboxes(&rt.config_dir).await;
        let ids = role_ids(&rt.config_dir, &boxes).await;
        let mut logins: Vec<String> = boxes.iter().map(|b| b.auth_user().to_lowercase()).collect();
        logins.dedup();
        for login in logins {
            let mine: Vec<&Account> = boxes.iter().filter(|b| b.auth_user().eq_ignore_ascii_case(&login) && ids.get(&b.email).and_then(|r| r.inbox.as_ref()).is_some()).collect();
            let Some(first) = mine.first() else { continue };
            let calls: Vec<(&str, Value)> = mine
                .iter()
                .map(|b| {
                    let inbox = ids[&b.email].inbox.clone().unwrap_or_default();
                    ("Email/query", json!({"accountId": session_id_of(b), "limit": 1, "calculateTotal": true,
                        "filter": {"operator": "AND", "conditions": [{"inMailbox": inbox}, {"notKeyword": "$seen"}, {"notKeyword": "$junk"},
                            {"operator": "OR", "conditions": [{"hasKeyword": "important"}, {"hasKeyword": "needs-reply"}]}]}}))
                })
                .collect();
            let login_acct = Account { account_id: None, login: None, email: first.auth_user().to_string(), ..(*first).clone() };
            match jmap(&login_acct, calls).await {
                Ok(r) => {
                    for (b, x) in mine.iter().zip(r.iter()) {
                        let n = x["total"].as_u64().unwrap_or(0);
                        total += n;
                        if n > 0 {
                            accounts.push(json!({"email": b.email, "unread": n}));
                        }
                    }
                }
                Err(e) => accounts.push(json!({"email": login, "error": e.msg})),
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

/// Ids already announced (or present when the mailbox was first checked), per mailbox.
fn load_known(dir: &Path) -> BTreeMap<String, Vec<String>> {
    std::fs::read_to_string(dir.join("mail_seen.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Which of `unseen` (newest first) are new for this mailbox, and the list to remember.
/// `known` = None means the mailbox has never been checked: nothing is announced.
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

/// What to announce for a mailbox in a given mode: "important" = unread mail the sorter flagged
/// important or needs-reply; "all" = every unread inbox message; "none" = nothing. Never Junk.
pub fn notice_filter(mode: &str, inbox: &str) -> Option<Value> {
    let base = |extra: Vec<Value>| {
        let mut c = vec![json!({"inMailbox": inbox}), json!({"notKeyword": "$seen"}), json!({"notKeyword": "$junk"}), json!({"notKeyword": "$notjunk"})];
        c.extend(extra);
        json!({"operator": "AND", "conditions": c})
    };
    match mode {
        "none" => None,
        "all" => Some(base(vec![])),
        _ => Some(base(vec![json!({"operator": "OR", "conditions": [{"hasKeyword": "important"}, {"hasKeyword": "needs-reply"}]})])),
    }
}

/// One round over every mailbox reachable from the stored logins.
async fn check_all(dir: &Path) {
    let settings = load(dir);
    let boxes = all_mailboxes(dir).await;
    let ids = role_ids(dir, &boxes).await;
    let mut known = load_known(dir);
    let mut logins: Vec<String> = boxes.iter().map(|b| b.auth_user().to_lowercase()).collect();
    logins.dedup();
    for login in logins {
        let mut calls: Vec<(&str, Value)> = vec![];
        let mut order: Vec<&Account> = vec![];
        for b in boxes.iter().filter(|b| b.auth_user().eq_ignore_ascii_case(&login)) {
            let mode = settings.modes.get(&b.email.to_lowercase()).map(String::as_str).unwrap_or("important");
            let Some(f) = ids.get(&b.email).and_then(|r| r.inbox.as_deref()).and_then(|i| notice_filter(mode, i)) else { continue };
            let n = calls.len();
            let aid = session_id_of(b);
            calls.push(("Email/query", json!({"accountId": aid, "filter": f, "sort": [{"property": "receivedAt", "isAscending": false}], "limit": 25})));
            calls.push(("Email/get", json!({"accountId": aid, "#ids": {"resultOf": format!("c{n}"), "name": "Email/query", "path": "/ids"}, "properties": ["from", "subject", "receivedAt", "keywords"]})));
            order.push(b);
        }
        let Some(first) = boxes.iter().find(|b| b.auth_user().eq_ignore_ascii_case(&login)) else { continue };
        if calls.is_empty() {
            continue;
        }
        let login_acct = Account { account_id: None, login: None, email: first.auth_user().to_string(), ..first.clone() };
        let r = match jmap(&login_acct, calls).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mail check for {login}: {} ({})", e.msg, e.kind);
                continue;
            }
        };
        for (k, b) in order.iter().enumerate() {
            let list = r.get(2 * k + 1).and_then(|x| x["list"].as_array()).cloned().unwrap_or_default();
            let unseen: Vec<String> = list.iter().filter_map(|e| e["id"].as_str().map(str::to_string)).collect();
            let key = b.email.to_lowercase();
            let (fresh, keep) = new_ids(known.get(&key), &unseen);
            {
                let mut q = queue().lock().unwrap();
                for id in &fresh {
                    if let Some(e) = list.iter().find(|e| e["id"] == id.as_str()) {
                        q.push_back(json!({"account": b.email, "id": id, "from": addr_text(&e["from"]), "subject": e["subject"].as_str().unwrap_or("(no subject)"),
                            "important": kw(e, "important"), "needs_reply": kw(e, "needs-reply")}));
                    }
                }
                while q.len() > MAX_NOTICES {
                    q.pop_front();
                }
            }
            known.insert(key, keep);
        }
    }
    let _ = crate::buzz_api::write_private_pub(&dir.join("mail_seen.json"), &serde_json::to_string(&known).unwrap_or_default());
}

/// Re-saves mail.json sealed when the app has given us a key (older builds stored the password plain).
fn migrate_sealing(dir: &Path) {
    if vault_key().is_none() {
        return;
    }
    let v: Value = std::fs::read_to_string(dir.join("mail.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let plain = v["accounts"].as_array().map(|a| a.iter().any(|x| x["password"].as_str().map(|p| !p.starts_with("enc1:")).unwrap_or(false))).unwrap_or(false);
    if plain {
        let s = load(dir);
        let _ = save(dir, &s);
    }
}

/// Checks every mailbox once a minute while the phone is online and notices are on.
pub fn spawn_poller(config_dir: PathBuf) {
    migrate_sealing(&config_dir);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let s = load(&config_dir);
            if s.notify && !s.accounts.is_empty() && nautik9_lemonade::is_online() {
                check_all(&config_dir).await;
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
        assert_eq!(load(d.path()), Settings { accounts: vec![], notify: true, modes: Default::default() });
        let s = Settings { accounts: vec![Account { email: "a@b.org".into(), password: "pw".into(), url: DEFAULT_URL.into(), account_id: None, login: None }], notify: false, modes: [("a@b.org".to_string(), "all".to_string())].into() };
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
    fn sealed_password_round_trips_and_is_not_plain() {
        let key = [7u8; 32];
        let sealed = seal_with(&key, "hunter2-not-real").unwrap();
        assert!(sealed.starts_with("enc1:") && !sealed.contains("hunter2"));
        assert_eq!(unseal_with(&key, &sealed).as_deref(), Some("hunter2-not-real"));
        assert_eq!(unseal_with(&[8u8; 32], &sealed), None, "wrong key must not open it");
        assert_ne!(seal_with(&key, "x").unwrap(), seal_with(&key, "x").unwrap(), "fresh nonce each time");
    }

    #[test]
    fn notice_modes() {
        assert!(notice_filter("none", "i").is_none());
        let important = notice_filter("important", "i").unwrap().to_string();
        assert!(important.contains("needs-reply") && important.contains("$junk"));
        let all = notice_filter("all", "i").unwrap().to_string();
        assert!(!all.contains("needs-reply") && all.contains("$seen"));
        assert!(notice_filter("anything-else", "i").unwrap().to_string().contains("important"), "unknown mode falls back to important");
    }

    #[test]
    fn summary_shows_sorter_flags() {
        let e = json!({"id": "m1", "keywords": {"needs-reply": true, "important": true, "nk9-class-person": true}});
        let s = summary(&e);
        assert_eq!((s["needs_reply"].clone(), s["important"].clone(), s["class"].clone(), s["junk"].clone()), (json!(true), json!(true), json!("person"), json!(false)));
        let answered = json!({"id": "m2", "keywords": {"needs-reply": true, "$answered": true}});
        assert_eq!(summary(&answered)["needs_reply"], false);
    }

    #[test]
    fn view_filters() {
        let ids = RoleIds { inbox: Some("a".into()), junk: Some("c".into()) };
        assert_eq!(view_filter("spam", &ids).unwrap(), json!({"inMailbox": "c"}));
        assert!(view_filter("all", &ids).unwrap().to_string().contains("$junk"));
        assert!(view_filter("needs-reply", &RoleIds::default()).is_none());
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
