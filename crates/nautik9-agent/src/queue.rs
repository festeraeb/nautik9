//! The task queue and autonomous mode (Jade Vault 2.26 "Autonomy", the `sched` tool).
//!
//! OFF until the owner turns it on. When on, Mack works through the queue one slice at a time:
//!
//! 1. **Interrupts**, in arrival order. Mack may hold at most 3 of his own.
//! 2. **Priority queue**, one-off work: highest priority (0-100) first. Waiting adds up to 40 (full
//!    after 4 hours); a deadline within a day, an hour, or passed adds 10, 30 or 50.
//! 3. **Round robin**, long goals: slices of 2, 4 or 8 model calls by level. A goal that uses its whole
//!    slice drops a level (longer slices, later turns), one that waited 30 minutes rises one.
//!
//! When tiers 2 and 3 both have work, tier 3 gets every `rr_every`-th turn.
//!
//! Limits: model calls per hour and per day, quiet hours, and a pause while the owner uses the app.
//! Tools are an allow list (see `turn`): anything else blocks the task until the owner presses Allow.
//! The switch, the limits and the permissions exist only in the owner's API, never in the model's tool,
//! and the state is in the session database, not in a note, so `write` cannot change it.
//! The log is the note `Jade/Autonomy/log.md`.

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use crate::agent::Agent;
use crate::gantt;
use crate::playbook::Asker;
use crate::store::Store;
use crate::tools::{note_by_path, write_note, Tool, ToolCtx};
use crate::turn::{self, Slice, Turn};

pub const LOG_PATH: &str = "Jade/Autonomy/log.md";
const SLICES: [usize; 3] = [2, 4, 8];
const MAX_SLICES: u32 = 40;
const MAX_LIVE: usize = 200;
const KEEP_ENDED: usize = 100;
const HISTORY: usize = 60;
const RISE_SECS: i64 = 30 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub on: bool,
    pub steps_hour: u32,
    pub steps_day: u32,
    /// Quiet hours, local time `HH:MM`; the same time twice = none.
    pub quiet_from: String,
    pub quiet_to: String,
    pub pause_active_secs: i64,
    pub rr_every: u32,
    /// Turn Mack's ready plan tasks into goals.
    pub work_on_plans: bool,
    /// Also use the model on the phone (battery) when home cannot be reached.
    pub local_model: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { on: false, steps_hour: 60, steps_day: 600, quiet_from: "23:00".into(), quiet_to: "07:00".into(), pause_active_secs: 90, rr_every: 4, work_on_plans: true, local_model: false }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum St {
    Ready,
    Paused,
    Blocked,
    Done,
    Failed,
    Cancelled,
}

impl St {
    fn ended(self) -> bool {
        matches!(self, St::Done | St::Failed | St::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: u64,
    pub title: String,
    /// goal | prompt | playbook | flow | lisp
    pub kind: String,
    pub payload: String,
    pub tier: u8,
    pub priority: i64,
    pub state: St,
    /// `owner` or `mack`.
    pub by: String,
    pub created: i64,
    pub start_at: Option<i64>,
    pub due: Option<i64>,
    pub level: usize,
    pub level_since: i64,
    pub last_run: Option<i64>,
    pub slices: u32,
    pub steps: u32,
    /// Runs in a row in which no model answered.
    pub misses: u32,
    /// What Mack left for his next slice, or the result.
    pub note: String,
    /// Permissions the task waits for.
    pub needs: BTreeSet<String>,
    pub allowed: BTreeSet<String>,
    pub denied: BTreeSet<String>,
    pub session: Option<String>,
    /// (plan, task id) when it came from Plans.
    pub plan: Option<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Ran {
    pub at: i64,
    pub task: u64,
    pub title: String,
    pub tier: u8,
    pub steps: u32,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct State {
    pub settings: Settings,
    pub tasks: Vec<Task>,
    pub next_id: u64,
    pub history: Vec<Ran>,
    /// (time, model calls) of the last 24 hours and more.
    pub used: Vec<(i64, u32)>,
    /// Tier-2 turns since tier 3 last had one.
    pub turns: u32,
    /// After runs without any model answering: not before this time.
    pub wait_until: i64,
}

fn clock(s: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(s, "%H:%M").map_err(|_| format!("`{s}` is not a time like 23:00"))
}

impl Settings {
    /// The owner's change; unknown keys and bad values are errors, nothing is half applied.
    pub fn patched(&self, p: &Value) -> Result<Settings, String> {
        let mut v = json!(self);
        for (k, x) in p.as_object().ok_or("settings must be an object")? {
            if v.get(k).is_none() {
                return Err(format!("unknown setting `{k}`"));
            }
            v[k] = x.clone();
        }
        let s: Settings = serde_json::from_value(v).map_err(|e| e.to_string())?;
        clock(&s.quiet_from)?;
        clock(&s.quiet_to)?;
        if !(2..=2000).contains(&s.steps_hour) || !(2..=20000).contains(&s.steps_day) {
            return Err("steps an hour must be 2 to 2000, a day 2 to 20000".into());
        }
        if !(2..=100).contains(&s.rr_every) || !(0..=3600).contains(&s.pause_active_secs) {
            return Err("rr_every must be 2 to 100, pause_active_secs 0 to 3600".into());
        }
        Ok(s)
    }

    pub fn quiet(&self, t: NaiveTime) -> bool {
        let (Ok(a), Ok(b)) = (clock(&self.quiet_from), clock(&self.quiet_to)) else { return true };
        if a <= b { t >= a && t < b } else { t >= a || t < b }
    }
}

impl Task {
    /// Tier-2 rank at `now`.
    pub fn rank(&self, now: i64) -> i64 {
        let wait = ((now - self.last_run.unwrap_or(self.created).max(self.start_at.unwrap_or(0))).max(0) * 40 / (4 * 3600)).min(40);
        let due = match self.due.map(|d| d - now) {
            Some(s) if s <= 0 => 50,
            Some(s) if s <= 3600 => 30,
            Some(s) if s <= 86400 => 10,
            _ => 0,
        };
        self.priority + wait + due
    }

    fn runnable(&self, now: i64) -> bool {
        self.state == St::Ready && self.start_at.is_none_or(|t| t <= now)
    }
}

impl State {
    fn used_since(&self, t: i64) -> u32 {
        self.used.iter().filter(|(at, _)| *at >= t).map(|(_, n)| n).sum()
    }

    /// Model calls left now: (this hour, today).
    pub fn left(&self, now: DateTime<FixedOffset>) -> (u32, u32) {
        let t = now.timestamp();
        let midnight = t - now.num_seconds_from_midnight() as i64;
        (self.settings.steps_hour.saturating_sub(self.used_since(t - 3600)), self.settings.steps_day.saturating_sub(self.used_since(midnight)))
    }

    /// Why nothing may run now, or None.
    pub fn held(&self, now: DateTime<FixedOffset>, last_activity: i64) -> Option<String> {
        let s = &self.settings;
        let t = now.timestamp();
        if !s.on {
            return Some("Autonomous mode is off".into());
        }
        if s.quiet(now.time()) {
            return Some(format!("Quiet hours until {}", s.quiet_to));
        }
        let (h, d) = self.left(now);
        if d < 2 {
            return Some("Today's step budget is used".into());
        }
        if h < 2 {
            return Some("This hour's step budget is used".into());
        }
        if t - last_activity < s.pause_active_secs {
            return Some("Paused while you use the app".into());
        }
        if t < self.wait_until {
            return Some("No model answered; trying again soon".into());
        }
        None
    }

    /// Raise goals that waited, then choose the next task.
    pub fn pick(&mut self, now: i64) -> Option<u64> {
        for t in self.tasks.iter_mut().filter(|t| t.tier == 3 && t.runnable(now)) {
            if t.level > 0 && now - t.level_since.max(t.last_run.unwrap_or(0)) >= RISE_SECS {
                t.level -= 1;
                t.level_since = now;
            }
        }
        let run = |tier: u8| self.tasks.iter().filter(move |t| t.tier == tier && t.runnable(now));
        if let Some(t) = run(1).min_by_key(|t| (t.level_since, t.id)) {
            return Some(t.id);
        }
        let two = run(2).max_by_key(|t| (t.rank(now), std::cmp::Reverse(t.id))).map(|t| t.id);
        let three = run(3).min_by_key(|t| (t.level, t.last_run.unwrap_or(0), t.id)).map(|t| t.id);
        match (two, three) {
            (Some(a), Some(b)) => {
                if self.turns + 1 >= self.settings.rr_every {
                    self.turns = 0;
                    Some(b)
                } else {
                    self.turns += 1;
                    Some(a)
                }
            }
            (a, b) => a.or(b),
        }
    }

    pub fn task(&mut self, id: u64) -> Result<&mut Task, String> {
        self.tasks.iter_mut().find(|t| t.id == id).ok_or_else(|| format!("no task {id}"))
    }

    pub fn add(&mut self, a: &Value, by: &str, now: i64) -> Result<Task, String> {
        let kind = a["kind"].as_str().unwrap_or("prompt");
        if !["goal", "prompt", "playbook", "flow", "lisp"].contains(&kind) {
            return Err(format!("unknown kind `{kind}`: goal, prompt, playbook, flow or lisp"));
        }
        let text = |k: &str| a[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let payload = text("payload").or_else(|| text("text")).or_else(|| text("title")).ok_or("missing `text`: what to do, or the name to run")?;
        if payload.len() > 20_000 {
            return Err("the text is longer than 20000 characters".into());
        }
        if self.tasks.iter().filter(|t| !t.state.ended()).count() >= MAX_LIVE {
            return Err(format!("the queue already holds {MAX_LIVE} open tasks"));
        }
        let tier = match a["tier"].as_u64() {
            None => if kind == "goal" { 3 } else { 2 },
            Some(n @ 1..=3) => n as u8,
            Some(n) => return Err(format!("tier must be 1, 2 or 3, not {n}")),
        };
        if tier == 1 && by == "mack" && self.tasks.iter().filter(|t| t.tier == 1 && t.by == "mack" && !t.state.ended()).count() >= 3 {
            return Err("you already hold 3 interrupts; use tier 2".into());
        }
        let time = |k: &str| -> Result<Option<i64>, String> { text(k).map(|s| parse_time(&s)).transpose() };
        let start_at = match a["in_minutes"].as_i64() {
            Some(m) if (0..=525_600).contains(&m) => Some(now + m * 60),
            Some(_) => return Err("in_minutes must be 0 to 525600".into()),
            None => time("at")?,
        };
        self.next_id += 1;
        let t = Task {
            id: self.next_id,
            title: text("title").unwrap_or_else(|| payload.clone()).lines().next().unwrap_or("").chars().take(80).collect(),
            kind: kind.into(),
            payload,
            tier,
            priority: a["priority"].as_i64().unwrap_or(50).clamp(0, 100),
            state: St::Ready,
            by: by.into(),
            created: now,
            start_at,
            due: time("due")?,
            level: 0,
            level_since: now,
            last_run: None,
            slices: 0,
            steps: 0,
            misses: 0,
            note: String::new(),
            needs: BTreeSet::new(),
            allowed: BTreeSet::new(),
            denied: BTreeSet::new(),
            session: None,
            plan: None,
        };
        self.tasks.push(t.clone());
        Ok(t)
    }

    /// pause | resume | cancel | done for anyone; next | allow | deny only for the owner.
    pub fn act(&mut self, id: u64, act: &str, owner: bool, now: i64) -> Result<Task, String> {
        let t = self.task(id)?;
        if t.state.ended() {
            return Err(format!("task {id} has already ended"));
        }
        match act {
            "pause" => t.state = St::Paused,
            "resume" if !owner && (!t.needs.is_empty() || t.by == "owner") => return Err("only the owner can resume this task".into()),
            "resume" => {
                t.state = St::Ready;
                t.misses = 0;
                // Resumed after the 40-slice stop: another 40.
                if t.slices >= MAX_SLICES {
                    t.slices = 0;
                }
                t.needs.clear();
                t.start_at = None;
            }
            "cancel" if !owner && t.by == "owner" => return Err("this is the owner's task; ask them to cancel it".into()),
            "cancel" => t.state = St::Cancelled,
            "done" => t.state = St::Done,
            "next" | "allow" | "deny" if !owner => return Err(format!("only the owner can {act}")),
            "next" => {
                t.tier = 1;
                t.level_since = now;
                t.start_at = None;
                if t.state == St::Paused {
                    t.state = St::Ready;
                }
            }
            "allow" | "deny" => {
                if t.needs.is_empty() {
                    return Err(format!("task {id} is not waiting for a permission"));
                }
                let n = std::mem::take(&mut t.needs);
                if act == "allow" { t.allowed.extend(n) } else { t.denied.extend(n) }
                t.state = St::Ready;
            }
            other => return Err(format!("unknown action `{other}`")),
        }
        Ok(t.clone())
    }

    fn prune(&mut self, now: i64) {
        let ended = self.tasks.iter().filter(|t| t.state.ended()).count();
        let mut drop = ended.saturating_sub(KEEP_ENDED);
        // A plan task's record stays: it is what keeps an ended goal from being added again.
        self.tasks.retain(|t| {
            let go = drop > 0 && t.state.ended() && t.plan.is_none();
            if go {
                drop -= 1;
            }
            !go
        });
        self.used.retain(|(at, _)| now - at < 2 * 86400);
        let from = self.history.len().saturating_sub(HISTORY);
        self.history.drain(..from);
    }
}

/// `2027-01-31 18:00`, `2027-01-31` (end of that day is 23:59) or RFC 3339, local time.
fn parse_time(s: &str) -> Result<i64, String> {
    use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp());
    }
    let n = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d").map(|d| d.and_hms_opt(23, 59, 0).unwrap()))
        .map_err(|_| format!("`{s}` is not a time like 2027-01-31 18:00"))?;
    Local.from_local_datetime(&n).earliest().map(|t| t.timestamp()).ok_or_else(|| format!("`{s}` does not exist here (clock change)"))
}

#[derive(Debug, PartialEq, Clone)]
pub enum Status {
    Done,
    Continue(String),
    Blocked(String),
    Missing,
}

/// The last `STATUS:` line of a slice's answer.
pub fn status(text: &str) -> Status {
    let clean = |l: &str| l.trim().trim_matches(|c| c == '*' || c == '`' || c == '#' || c == ' ').to_string();
    let Some(l) = text.lines().rev().map(clean).find(|l| l.to_uppercase().starts_with("STATUS:")) else { return Status::Missing };
    let rest = l["STATUS:".len()..].trim_matches(|c: char| c == '*' || c.is_whitespace()).to_string();
    let low = rest.to_lowercase();
    let tail = |n: usize| rest.get(n..).unwrap_or("").trim_start_matches(|c: char| c.is_whitespace() || ":-—–*".contains(c)).to_string();
    if low.starts_with("done") {
        Status::Done
    } else if low.starts_with("continue") {
        Status::Continue(tail(8))
    } else if low.starts_with("blocked") {
        Status::Blocked(tail(7))
    } else {
        Status::Missing
    }
}

// ── storage ─────────────────────────────────────────────────────────────────

pub async fn get(s: &Store) -> Result<State, String> {
    Ok(match s.kv_get("queue", "state").await? {
        Some(v) => serde_json::from_value(v).map_err(|e| format!("queue state: {e}"))?,
        None => State::default(),
    })
}

pub async fn update<T>(s: &Store, f: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
    s.kv_update("queue", "state", |v| {
        let mut st: State = match v {
            Some(v) => serde_json::from_value(v).map_err(|e| format!("queue state: {e}"))?,
            None => State::default(),
        };
        let out = f(&mut st)?;
        Ok((json!(st), out))
    })
    .await
}

// ── runner ──────────────────────────────────────────────────────────────────

pub struct Runner {
    agent: Arc<Agent>,
    activity: AtomicI64,
    current: Mutex<Option<(u64, Arc<Slice>)>>,
    busy: AtomicBool,
}

struct Outcome {
    state: St,
    note: String,
    /// Whether the slice was used up (tier 3 drops a level).
    full: bool,
    /// No model answered: not the task's fault.
    missed: bool,
}

const RULES: &str = "You are working on your own; nobody is reading along, so do not ask questions in the answer. \
Use your tools, do one useful piece of work, and keep results in notes (your next slice remembers only what you write at the end here). \
Never claim something you did not do. Tools that reach outside the vault may need the owner's permission.\n\
End your answer with a short note for your next slice (what is done, where it is, what comes next) and then exactly one last line:\n\
STATUS: done\nSTATUS: continue - the next step\nSTATUS: blocked: what you need from the owner";

impl Runner {
    pub fn new(agent: Arc<Agent>) -> Arc<Self> {
        Arc::new(Runner { agent, activity: AtomicI64::new(0), current: Mutex::new(None), busy: AtomicBool::new(false) })
    }

    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(std::time::Duration::from_secs(5));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                if let Err(e) = me.tick(chrono::Local::now().fixed_offset()).await {
                    tracing::warn!("queue: {e}");
                }
            }
        })
    }

    /// The owner tapped, typed or chatted.
    pub fn touch(&self) {
        self.activity.store(chrono::Local::now().timestamp(), Ordering::Relaxed);
    }

    /// End the running slice at its next step (only that of `task`, when given).
    pub fn stop(&self, task: Option<u64>) {
        if let Some((id, s)) = self.current.lock().unwrap().as_ref() {
            if task.is_none_or(|t| t == *id) {
                s.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn running(&self) -> Option<u64> {
        self.current.lock().unwrap().as_ref().map(|c| c.0)
    }

    pub async fn view(&self, now: DateTime<FixedOffset>) -> Result<Value, String> {
        let st = get(&self.agent.ctx.store).await?;
        let (h, d) = st.left(now);
        let ready = st.tasks.iter().filter(|t| t.runnable(now.timestamp())).count();
        let line = match (self.running(), st.held(now, self.activity.load(Ordering::Relaxed))) {
            (Some(id), _) => format!("Working on: {}", st.tasks.iter().find(|t| t.id == id).map(|t| t.title.as_str()).unwrap_or("a task")),
            (None, Some(why)) => why,
            (None, None) if ready == 0 => "Nothing is ready".into(),
            (None, None) => format!("{ready} ready"),
        };
        Ok(json!({"settings": st.settings, "tasks": st.tasks, "history": st.history, "left_hour": h, "left_day": d, "status": line, "running": self.running(), "now": now.timestamp(), "waiting": st.tasks.iter().filter(|t| t.state == St::Blocked).count()}))
    }

    /// Goals for Mack's plan tasks that can start. A plan task gets one queue task, ever.
    async fn from_plans(&self, now: i64) -> Result<(), String> {
        let c = &self.agent.ctx;
        let mut found = Vec::new();
        for n in gantt::names(c).await? {
            let Ok(p) = gantt::load(c, &n).await else { continue };
            for t in p.ready_for_mack(gantt::today()) {
                found.push(((n.clone(), t.id.clone()), t.name.clone(), format!("Plan `{}`, task {}: {}{}", p.title, t.id, t.name, if t.notes.is_empty() { String::new() } else { format!("\nNotes: {}", t.notes) })));
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        update(&c.store, |s| {
            for (key, name, text) in found {
                if !s.tasks.iter().any(|t| t.plan.as_ref() == Some(&key)) {
                    let id = s.add(&json!({"kind": "goal", "title": name, "text": text}), "mack", now)?.id;
                    s.task(id)?.plan = Some(key);
                }
            }
            Ok(())
        })
        .await
    }

    /// Run at most one slice. Ok(None) = nothing to do, or not allowed now.
    pub async fn tick(&self, now: DateTime<FixedOffset>) -> Result<Option<u64>, String> {
        let store = &self.agent.ctx.store;
        let st = get(store).await?;
        if st.held(now, self.activity.load(Ordering::Relaxed)).is_some() || self.busy.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        let out = self.run_one(st.settings.work_on_plans, now).await;
        *self.current.lock().unwrap() = None;
        self.busy.store(false, Ordering::Release);
        out
    }

    async fn run_one(&self, plans: bool, now: DateTime<FixedOffset>) -> Result<Option<u64>, String> {
        let (store, ts) = (&self.agent.ctx.store, now.timestamp());
        if plans {
            self.from_plans(ts).await?;
        }
        let picked = update(store, |s| {
            let left = s.left(now);
            let id = s.pick(ts);
            let local = s.settings.local_model;
            Ok(id.and_then(|id| s.tasks.iter().find(|t| t.id == id).cloned()).map(|t| (t, left.0.min(left.1) as usize, local)))
        })
        .await?;
        let Some((task, left, local)) = picked else { return Ok(None) };
        let want = match task.kind.as_str() {
            "goal" if task.tier == 3 => SLICES[task.level.min(2)],
            _ => 8,
        };
        let slice = Arc::new(Slice { allowed: task.allowed.clone(), denied: task.denied.clone(), max_steps: want.min(left), ..Default::default() });
        *self.current.lock().unwrap() = Some((task.id, slice.clone()));
        // The owner may have pressed Stop between the check and this line.
        if !get(store).await?.settings.on {
            return Ok(None);
        }
        let sid = match &task.session {
            Some(s) if store.exists(s).await? => s.clone(),
            _ => store.create_session(&format!("🗂 {}", task.title)).await?,
        };
        let scope = Turn { slice: Some(slice.clone()), route: None, skip_offline: !local };
        let mut o = turn::scope(scope, self.work(&task, &sid, &slice)).await;
        let asked = slice.asked.lock().unwrap().clone();
        if !asked.is_empty() && o.state != St::Done && !o.missed {
            o.state = St::Blocked;
        }
        let steps = slice.steps.load(Ordering::Relaxed) as u32;
        let stopped = slice.stop.load(Ordering::Relaxed);
        let end = chrono::Local::now().timestamp().max(ts);
        let result = update(store, |s| {
            s.used.push((end, steps));
            s.wait_until = if o.missed && !stopped { end + 300 } else { 0 };
            let t = s.task(task.id)?;
            t.session = Some(sid.clone());
            t.last_run = Some(end);
            t.steps += steps;
            // What the owner did meanwhile (pause, cancel, done) stands.
            if t.state == St::Ready {
                if stopped {
                    // Unfinished through no fault of its own: it keeps its place and its earlier note.
                } else if o.missed {
                    t.misses += 1;
                    if t.misses >= 6 {
                        t.state = St::Blocked;
                        t.note = o.note.clone();
                    }
                } else {
                    t.misses = 0;
                    t.slices += 1;
                    t.note = o.note.clone();
                    t.state = o.state;
                    if o.state == St::Blocked {
                        t.needs = asked.clone();
                    }
                    if t.state == St::Ready && t.slices >= MAX_SLICES {
                        t.state = St::Blocked;
                        t.note = format!("Not finished after {MAX_SLICES} slices. Last note: {}", t.note);
                    }
                    if t.tier == 3 && o.full && t.level < 2 {
                        t.level += 1;
                        t.level_since = end;
                    }
                }
            }
            let word = if stopped { "stopped".to_string() } else if o.missed { "no model".into() } else { json!(t.state).as_str().unwrap_or("").to_string() };
            let done = (t.state == St::Done).then(|| t.plan.clone()).flatten();
            let r = Ran { at: end, task: t.id, title: t.title.clone(), tier: t.tier, steps, result: word.clone() };
            s.history.push(r);
            s.prune(end);
            Ok((word, done))
        })
        .await?;
        if let Some((plan, id)) = result.1 {
            if let Err(e) = gantt::change(&self.agent.ctx, &plan, "update", &json!({"id": id, "percent": 100}), gantt::By::Mack { agreed: false }).await {
                self.log(now, &format!("plan `{plan}` task {id} could not be marked done: {e}")).await;
            }
        }
        let why = if asked.is_empty() { String::new() } else { format!(" (asks to use: {})", asked.into_iter().collect::<Vec<_>>().join(", ")) };
        self.log(now, &format!("#{} {} [tier {}, {} steps] {}{why}: {}", task.id, task.title, task.tier, steps, result.0, crate::schedule::one_line(&o.note, 240))).await;
        Ok(Some(task.id))
    }

    async fn work(&self, t: &Task, sid: &str, slice: &Slice) -> Outcome {
        let a = &self.agent;
        let end = |ok: bool, note: String| Outcome { state: if ok { St::Done } else { St::Failed }, note, full: false, missed: false };
        match t.kind.as_str() {
            "playbook" => {
                // Approved by the owner as this exact text, to run unattended: it runs as on a schedule.
                let (ok, note) = turn::scope(Turn::default(), crate::flow::playbook_job(a, &t.payload)).await;
                end(ok, note)
            }
            "flow" => {
                use crate::flow::{self, Event};
                // The queue runs it unattended, so it needs the owner's approval like any trigger does.
                let approved = match flow::load(&a.ctx, &t.payload).await {
                    Ok((_, _, sha)) => flow::is_approved(&a.ctx, &t.payload, &sha).await.unwrap_or(false),
                    Err(e) => return end(false, e.to_string()),
                };
                if !approved {
                    return end(false, format!("flow `{}` is not approved (or changed since)", t.payload));
                }
                match turn::scope(Turn::default(), flow::fire_logged(&a.ctx, &a.tools, Some(a.as_ref() as &dyn Asker), &t.payload, &Event::Manual(Value::Null))).await {
                    Ok(o) => end(o.ok, o.detail),
                    Err(e) => end(false, e.to_string()),
                }
            }
            "lisp" => {
                let arg = if t.payload.trim_start().starts_with(['(', ';', '[', '{']) { json!({"code": t.payload}) } else { json!({"file": t.payload}) };
                // The owner's own program needs no permission to start; what it calls does.
                let r = match a.tools.get("lisp") {
                    Some(l) if t.by == "owner" => l.call(&arg, &a.ctx).await,
                    Some(l) => turn::guard(l).call(&arg, &a.ctx).await,
                    None => Err("the lisp tool is not loaded".into()),
                };
                let waits = !slice.asked.lock().unwrap().is_empty();
                match r {
                    Err(note) if waits => Outcome { state: St::Blocked, note, full: false, missed: false },
                    Ok(n) => end(true, n),
                    Err(n) => end(false, n),
                }
            }
            kind => {
                let goal = kind == "goal";
                let mut p = format!("{}\n\nYour {}:\n{}\n", RULES, if goal { "goal (over several slices)" } else { "task (finish it in this slice if you can)" }, t.payload);
                if !t.note.is_empty() {
                    p.push_str(&format!("\nYour note from the last slice:\n{}\n", t.note));
                }
                for (w, l) in [("The owner allowed", &t.allowed), ("The owner refused", &t.denied)] {
                    if !l.is_empty() {
                        p.push_str(&format!("\n{w}: {}\n", l.iter().cloned().collect::<Vec<_>>().join(", ")));
                    }
                }
                p.push_str(&format!("\nThis is slice {}, with {} model calls.", t.slices + 1, slice.max_steps));
                match a.slice(sid, &p, slice.max_steps).await {
                    Ok((reply, _, _)) => {
                        let text = reply.unwrap_or_default();
                        let note: String = text.lines().filter(|l| !l.to_uppercase().contains("STATUS:")).collect::<Vec<_>>().join("\n").trim().chars().take(3000).collect();
                        let full = slice.steps.load(Ordering::Relaxed) >= slice.max_steps;
                        let (state, note) = match status(&text) {
                            Status::Done => (St::Done, note),
                            Status::Continue(n) => (St::Ready, format!("{note}\nNext: {n}")),
                            Status::Blocked(n) => (St::Blocked, format!("{note}\nNeeds: {n}")),
                            // A one-off request with an answer is done; a goal goes on until it says so.
                            Status::Missing if !goal && !text.is_empty() => (St::Done, note),
                            Status::Missing => (St::Ready, note),
                        };
                        Outcome { state, note: note.trim().to_string(), full, missed: false }
                    }
                    Err(f) => {
                        let used_up = f.error.contains("used up");
                        Outcome { state: St::Ready, note: if used_up { t.note.clone() } else { format!("{} ({})", f.error, f.attempts.join("; ")) }, full: used_up, missed: !used_up }
                    }
                }
            }
        }
    }

    async fn log(&self, now: DateTime<FixedOffset>, line: &str) {
        let v = &self.agent.ctx.vault;
        let old = note_by_path(v, LOG_PATH).await.ok().flatten().map(|n| n.content).unwrap_or_default();
        let mut l: Vec<String> = old.lines().map(str::to_string).collect();
        l.push(format!("{} {line}", now.format("%Y-%m-%d %H:%M")));
        let from = l.len().saturating_sub(500);
        if let Err(e) = write_note(v, LOG_PATH, &l[from..].join("\n")).await {
            tracing::warn!("autonomy log: {e}");
        }
    }
}

// ── tool ────────────────────────────────────────────────────────────────────

pub struct SchedTool;

fn line(t: &Task) -> String {
    format!("#{} [{} tier {} {}] {}{}", t.id, json!(t.state).as_str().unwrap_or(""), t.tier, t.kind, t.title, if t.needs.is_empty() { String::new() } else { format!(" (waits for permission: {})", t.needs.iter().cloned().collect::<Vec<_>>().join(", ")) })
}

#[async_trait]
impl Tool for SchedTool {
    fn name(&self) -> &str {
        "sched"
    }
    fn description(&self) -> &str {
        "The task queue you work through on your own when the user has turned autonomous mode on. Actions: add (kind goal|prompt|playbook|flow|lisp, title, text = what to do or the name to run, priority 0-100, tier 1 urgent / 2 one-off / 3 long goal, at or in_minutes to start later, due), list, show (id), pause (id), resume (id), cancel (id), done (id), log, status. For work at fixed times use `schedule` instead. You cannot turn autonomous mode on or give yourself permissions."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"action":{"type":"string","enum":["add","list","show","pause","resume","cancel","done","log","status"]},"id":{"type":"integer"},"kind":{"type":"string","enum":["goal","prompt","playbook","flow","lisp"]},"title":{"type":"string"},"text":{"type":"string"},"priority":{"type":"integer"},"tier":{"type":"integer"},"at":{"type":"string","description":"YYYY-MM-DD HH:MM"},"in_minutes":{"type":"integer"},"due":{"type":"string","description":"YYYY-MM-DD or YYYY-MM-DD HH:MM"}},"required":["action"]})
    }
    async fn call(&self, a: &Value, c: &ToolCtx) -> Result<String, String> {
        let now = chrono::Local::now().fixed_offset();
        let id = || a["id"].as_u64().ok_or_else(|| "missing `id`".to_string());
        match a["action"].as_str().ok_or("missing `action`")? {
            "add" => {
                let (t, on) = update(&c.store, |s| s.add(a, "mack", now.timestamp()).map(|t| (t, s.settings.on))).await?;
                Ok(format!("added {}{}", line(&t), if on { "" } else { " (autonomous mode is off: it waits until the user turns it on in the Queue tab)" }))
            }
            "list" => {
                let s = get(&c.store).await?;
                let v: Vec<String> = s.tasks.iter().filter(|t| !t.state.ended()).map(line).collect();
                Ok(if v.is_empty() { "the queue is empty".into() } else { v.join("\n") })
            }
            "show" => {
                let i = id()?;
                let mut s = get(&c.store).await?;
                let t = s.task(i)?;
                Ok(format!("{}\n{}\nslices {}, steps {}\nnote: {}", line(t), t.payload, t.slices, t.steps, t.note))
            }
            act @ ("pause" | "resume" | "cancel" | "done") => {
                let i = id()?;
                update(&c.store, |s| s.act(i, act, false, now.timestamp())).await.map(|t| line(&t))
            }
            "log" => Ok(note_by_path(&c.vault, LOG_PATH).await?.map(|n| n.content.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")).unwrap_or_else(|| "nothing has run yet".into())),
            "status" => {
                let s = get(&c.store).await?;
                let (h, d) = s.left(now);
                Ok(format!("autonomous mode {}; quiet {} to {}; steps left: {h} this hour, {d} today; {} open tasks", if s.settings.on { "on" } else { "off" }, s.settings.quiet_from, s.settings.quiet_to, s.tasks.iter().filter(|t| !t.state.ended()).count()))
            }
            other => Err(format!("unknown action `{other}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> State {
        State { settings: Settings { on: true, ..Default::default() }, ..Default::default() }
    }
    fn add(s: &mut State, v: Value) -> u64 {
        s.add(&v, "owner", 1000).unwrap().id
    }
    fn at(h: u32, m: u32) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(&format!("2027-01-04T{h:02}:{m:02}:00-05:00")).unwrap()
    }

    #[test]
    fn interrupts_first_then_priority() {
        let mut s = st();
        let low = add(&mut s, json!({"text":"low","priority":20}));
        let high = add(&mut s, json!({"text":"high","priority":80}));
        assert_eq!(s.pick(1000), Some(high));
        s.act(low, "next", true, 1001).unwrap();
        assert_eq!(s.pick(1001), Some(low));
    }

    #[test]
    fn waiting_and_deadlines_raise_the_rank() {
        let mut s = st();
        let a = add(&mut s, json!({"text":"a","priority":50}));
        s.task(a).unwrap().due = Some(10_000);
        let t = s.task(a).unwrap().clone();
        assert_eq!(t.rank(1000), 60, "due within a day");
        assert_eq!(t.rank(10_000 - 3600), 50 + 30 + 15);
        assert_eq!(t.rank(10_000), 50 + 50 + 25);
        assert_eq!(t.rank(1_000_000), 50 + 50 + 40, "waiting stops at 40");
    }

    #[test]
    fn goals_get_every_fourth_turn() {
        let mut s = st();
        let p = add(&mut s, json!({"text":"p","priority":100}));
        let g = add(&mut s, json!({"text":"g","kind":"goal"}));
        let got: Vec<u64> = (0..8).map(|_| s.pick(1000).unwrap()).collect();
        assert_eq!(got, [p, p, p, g, p, p, p, g]);
    }

    #[test]
    fn a_goal_that_waited_rises_a_level() {
        let mut s = st();
        let g = add(&mut s, json!({"text":"g","kind":"goal"}));
        let t = s.task(g).unwrap();
        (t.level, t.level_since, t.last_run) = (2, 1000, Some(1000));
        s.pick(1000 + RISE_SECS - 1);
        assert_eq!(s.task(g).unwrap().level, 2);
        s.pick(1000 + RISE_SECS);
        assert_eq!(s.task(g).unwrap().level, 1);
        s.pick(1000 + RISE_SECS + 5);
        assert_eq!(s.task(g).unwrap().level, 1, "one level per half hour");
    }

    #[test]
    fn a_task_waits_for_its_start_time() {
        let mut s = st();
        let v = s.add(&json!({"text":"later","in_minutes":10}), "owner", 1000).unwrap();
        assert_eq!(s.pick(1000), None);
        assert_eq!(s.pick(1600), Some(v.id));
    }

    #[test]
    fn limits_hold_it_back() {
        let mut s = st();
        assert_eq!(s.held(at(12, 0), 0), None);
        assert!(s.held(at(23, 30), 0).unwrap().contains("Quiet"));
        assert!(s.held(at(6, 59), 0).unwrap().contains("Quiet"));
        assert_eq!(s.held(at(7, 0), 0), None);
        assert!(s.held(at(12, 0), at(12, 0).timestamp() - 89).unwrap().contains("use the app"));
        s.used.push((at(11, 30).timestamp(), 59));
        assert!(s.held(at(12, 0), 0).unwrap().contains("hour"));
        assert_eq!(s.held(at(12, 31), 0), None);
        s.used.push((at(8, 0).timestamp(), 541));
        assert!(s.held(at(14, 0), 0).unwrap().contains("Today"));
        s.settings.on = false;
        assert!(s.held(at(12, 0), 0).unwrap().contains("off"));
        assert!(!Settings::default().on, "ships switched off");
    }

    #[test]
    fn settings_are_checked() {
        let s = Settings::default();
        assert!(s.patched(&json!({"quiet_from":"25:00"})).is_err());
        assert!(s.patched(&json!({"steps_hour":0})).is_err());
        assert!(s.patched(&json!({"free_tools":["sandbox"]})).is_err(), "unknown keys are not swallowed");
        let n = s.patched(&json!({"quiet_from":"00:00","quiet_to":"00:00"})).unwrap();
        assert!(!n.quiet(clock("03:00").unwrap()), "same time twice = no quiet hours");
    }

    #[test]
    fn the_model_cannot_give_itself_permission() {
        let mut s = st();
        let id = s.add(&json!({"text":"x"}), "mack", 1000).unwrap().id;
        let t = s.task(id).unwrap();
        t.state = St::Blocked;
        t.needs.insert("http_request".into());
        for a in ["allow", "deny", "next", "resume"] {
            assert!(s.act(id, a, false, 1000).is_err(), "{a}");
        }
        s.act(id, "allow", true, 1000).unwrap();
        assert!(s.task(id).unwrap().allowed.contains("http_request") && s.task(id).unwrap().state == St::Ready);
        for _ in 0..3 {
            s.add(&json!({"text":"i","tier":1}), "mack", 1000).unwrap();
        }
        assert!(s.add(&json!({"text":"i","tier":1}), "mack", 1000).unwrap_err().contains("3 interrupts"));
        assert!(s.add(&json!({"text":"i","tier":1}), "owner", 1000).is_ok());
    }

    #[test]
    fn status_lines() {
        assert_eq!(status("did it\nSTATUS: done"), Status::Done);
        assert_eq!(status("x\n**STATUS: continue — read the log**"), Status::Continue("read the log".into()));
        assert_eq!(status("status: blocked: needs a key\n\n"), Status::Blocked("needs a key".into()));
        assert_eq!(status("all done"), Status::Missing);
        assert_eq!(status("STATUS: maybe"), Status::Missing);
        assert_eq!(status("STATUS: continue"), Status::Continue(String::new()));
    }

    #[test]
    fn old_tasks_go_but_plan_records_stay() {
        let mut s = st();
        for k in 0..(KEEP_ENDED + 20) {
            let id = add(&mut s, json!({"text":"x"}));
            s.act(id, "done", true, 1000).unwrap();
            if k == 0 {
                s.task(id).unwrap().plan = Some(("p".into(), "t1".into()));
            }
        }
        s.prune(1000);
        assert_eq!(s.tasks.len(), KEEP_ENDED);
        assert!(s.tasks[0].plan.is_some());
    }
}
