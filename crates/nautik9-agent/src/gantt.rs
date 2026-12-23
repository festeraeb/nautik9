//! Plans: project timelines (Jade Vault 2.26 "Plans", the `gantt` tool).
//!
//! A plan is the note `Jade/Projects/<name>.json`. Dates are whole days: a task covers `start` up to,
//! not including, `start + days`; a milestone has 0 days. A task may start on the day its last
//! dependency ends. Moving a task pushes the tasks that depend on it later when they would start too
//! early, never earlier.
//!
//! Owners: `me` (the owner of the vault) and `mack`. The model may add tasks for the owner, but a
//! change to an existing `me` task needs `owner_agreed: true`, and in autonomous work it is refused
//! outright, because nobody is there to agree.

use async_trait::async_trait;
use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::tools::{note_by_path, write_note, Tool, ToolCtx};

pub const DIR: &str = "Jade/Projects/";
const MAX_TASKS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanTask {
    pub id: String,
    pub name: String,
    pub start: NaiveDate,
    #[serde(default)]
    pub days: u32,
    #[serde(default = "me")]
    pub owner: String,
    #[serde(default)]
    pub percent: u8,
    #[serde(default)]
    pub milestone: bool,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub notes: String,
}

fn me() -> String {
    "me".into()
}

impl PlanTask {
    pub fn end(&self) -> NaiveDate {
        self.start + Days::new(self.days as u64)
    }
    pub fn done(&self) -> bool {
        self.percent >= 100
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Plan {
    pub title: String,
    #[serde(default)]
    pub tasks: Vec<PlanTask>,
}

/// Who asks for a change.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum By {
    Owner,
    /// The model; `agreed` = it says the owner agreed in this chat.
    Mack { agreed: bool },
}

pub fn valid_name(n: &str) -> bool {
    !n.trim().is_empty() && n.len() <= 80 && n.trim() == n && !n.starts_with('.') && n.chars().all(|c| c.is_alphanumeric() || " -_.".contains(c))
}

pub fn path(name: &str) -> String {
    format!("{DIR}{name}.json")
}

fn date(v: &Value, k: &str) -> Result<Option<NaiveDate>, String> {
    match v[k].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").map(Some).map_err(|_| format!("`{k}` must be a date like 2027-01-31, not `{s}`")),
    }
}

impl Plan {
    fn idx(&self, id: &str) -> Result<usize, String> {
        self.tasks
            .iter()
            .position(|t| t.id == id)
            .or_else(|| {
                let same: Vec<usize> = self.tasks.iter().enumerate().filter(|(_, t)| t.name.eq_ignore_ascii_case(id)).map(|(i, _)| i).collect();
                (same.len() == 1).then(|| same[0])
            })
            .ok_or_else(|| format!("no task `{id}` in this plan"))
    }

    /// Dependencies first; Err names a task on a loop.
    fn order(&self) -> Result<Vec<usize>, String> {
        let at: HashMap<&str, usize> = self.tasks.iter().enumerate().map(|(i, t)| (t.id.as_str(), i)).collect();
        let mut left: Vec<usize> = self.tasks.iter().map(|t| t.deps.iter().filter(|d| at.contains_key(d.as_str())).count()).collect();
        let mut out: Vec<usize> = (0..self.tasks.len()).filter(|&i| left[i] == 0).collect();
        let mut k = 0;
        while k < out.len() {
            let id = &self.tasks[out[k]].id;
            for (j, t) in self.tasks.iter().enumerate() {
                let n = t.deps.iter().filter(|d| *d == id).count();
                if n > 0 {
                    left[j] -= n;
                    if left[j] == 0 {
                        out.push(j);
                    }
                }
            }
            k += 1;
        }
        if out.len() < self.tasks.len() {
            let t = (0..self.tasks.len()).find(|i| !out.contains(i)).unwrap();
            return Err(format!("the dependencies go in a circle (through `{}`)", self.tasks[t].name));
        }
        Ok(out)
    }

    /// A hand-edited file is checked before it is used.
    pub fn check(&self) -> Result<(), String> {
        if self.tasks.len() > MAX_TASKS {
            return Err(format!("a plan holds at most {MAX_TASKS} tasks"));
        }
        let mut ids = HashSet::new();
        for t in &self.tasks {
            if !ids.insert(&t.id) {
                return Err(format!("two tasks have the id `{}`", t.id));
            }
            if t.days > 3660 {
                return Err(format!("`{}` is longer than ten years", t.name));
            }
            if t.owner != "me" && t.owner != "mack" {
                return Err(format!("`{}`: the owner must be `me` or `mack`", t.name));
            }
        }
        for t in &self.tasks {
            if let Some(d) = t.deps.iter().find(|d| !ids.contains(d)) {
                return Err(format!("`{}` depends on `{d}`, which is not in the plan", t.name));
            }
        }
        self.order().map(|_| ())
    }

    fn earliest(&self, i: usize) -> Option<NaiveDate> {
        self.tasks[i].deps.iter().filter_map(|d| self.tasks.iter().find(|t| t.id == *d)).map(PlanTask::end).max()
    }

    /// Push tasks later until each starts after its dependencies. Finished tasks stay. Returns the
    /// moved tasks. With `keep_mine`, the owner's tasks are not moved and are returned as conflicts.
    pub fn push(&mut self, keep_mine: bool) -> Result<(Vec<String>, Vec<String>), String> {
        let (mut moved, mut kept) = (Vec::new(), Vec::new());
        for i in self.order()? {
            let Some(e) = self.earliest(i) else { continue };
            let t = &mut self.tasks[i];
            if t.start >= e || t.done() {
                continue;
            }
            if keep_mine && t.owner == "me" {
                kept.push(format!("{} (should start {e})", t.name));
            } else {
                t.start = e;
                moved.push(t.name.clone());
            }
        }
        Ok((moved, kept))
    }

    /// Ids of the tasks that set the finish date: no task there can slip a day without moving it.
    pub fn critical(&self) -> HashSet<String> {
        let (Ok(order), Some(finish)) = (self.order(), self.tasks.iter().map(PlanTask::end).max()) else { return HashSet::new() };
        let mut late: HashMap<&str, NaiveDate> = HashMap::new(); // latest allowed end
        for &i in order.iter().rev() {
            let t = &self.tasks[i];
            let l = self.tasks.iter().filter(|s| s.deps.contains(&t.id)).filter_map(|s| late.get(s.id.as_str()).map(|e| *e - Days::new(s.days as u64))).min().unwrap_or(finish);
            late.insert(&t.id, l);
        }
        self.tasks.iter().filter(|t| late.get(t.id.as_str()).is_some_and(|l| *l <= t.end())).map(|t| t.id.clone()).collect()
    }

    /// done | late | blocked | ready | waiting (its start date is still ahead).
    pub fn state(&self, t: &PlanTask, today: NaiveDate) -> &'static str {
        if t.done() {
            return "done";
        }
        // The last day of a task is the day before `end`; a milestone is late the day after its date.
        if if t.days == 0 { t.start < today } else { t.end() <= today } {
            return "late";
        }
        if t.deps.iter().any(|d| self.tasks.iter().any(|x| x.id == *d && !x.done())) {
            return "blocked";
        }
        if t.start > today { "waiting" } else { "ready" }
    }

    /// Mack's tasks that can be worked on now: dependencies done and start reached (late ones too).
    pub fn ready_for_mack(&self, today: NaiveDate) -> Vec<&PlanTask> {
        self.tasks.iter().filter(|t| t.owner == "mack" && !t.done() && t.start <= today && t.deps.iter().all(|d| self.tasks.iter().any(|x| x.id == *d && x.done()))).collect()
    }

    fn may(&self, i: usize, by: By) -> Result<(), String> {
        let t = &self.tasks[i];
        match by {
            By::Mack { .. } if t.owner == "me" && crate::turn::in_slice() => Err(format!("`{}` is the owner's task; it cannot be changed in autonomous work", t.name)),
            By::Mack { agreed: false } if t.owner == "me" => Err(format!("`{}` is the owner's task. Ask them first; when they agree, call again with owner_agreed: true", t.name)),
            _ => Ok(()),
        }
    }

    fn apply_fields(&mut self, i: usize, a: &Value) -> Result<(), String> {
        let start = date(a, "start")?;
        let end = date(a, "end")?;
        let deps = match a["deps"].as_array() {
            Some(l) => Some(l.iter().map(|d| self.idx(d.as_str().unwrap_or("")).map(|j| self.tasks[j].id.clone())).collect::<Result<Vec<_>, _>>()?),
            None => None,
        };
        let t = &mut self.tasks[i];
        if let Some(n) = a["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            t.name = n.chars().take(120).collect();
        }
        if let Some(s) = start {
            t.start = s;
        }
        if let Some(d) = a["days"].as_i64() {
            t.days = u32::try_from(d).ok().filter(|d| *d <= 3660).ok_or("`days` must be 0 to 3660")?;
        } else if let Some(e) = end {
            // `end` is the last day of the task, the way people say it.
            t.days = u32::try_from((e - t.start).num_days() + 1).ok().filter(|d| (1..=3660).contains(d)).ok_or("`end` must not be before `start`")?;
        }
        if let Some(m) = a["milestone"].as_bool() {
            t.milestone = m;
        }
        if t.milestone {
            t.days = 0;
        } else if t.days == 0 {
            t.days = 1;
        }
        if let Some(o) = a["owner"].as_str() {
            t.owner = match o.to_lowercase().as_str() {
                "me" | "owner" | "user" | "you" => "me".into(),
                "mack" | "jade" | "assistant" => "mack".into(),
                x => return Err(format!("owner must be `me` or `mack`, not `{x}`")),
            };
        }
        if let Some(p) = a["percent"].as_i64() {
            t.percent = u8::try_from(p).ok().filter(|p| *p <= 100).ok_or("`percent` must be 0 to 100")?;
        }
        if let Some(n) = a["notes"].as_str() {
            t.notes = n.chars().take(2000).collect();
        }
        if let Some(d) = deps {
            t.deps = d;
            t.deps.dedup();
        }
        Ok(())
    }

    /// One change. Returns what happened, in words. The plan is checked afterwards by the caller.
    pub fn op(&mut self, op: &str, a: &Value, by: By, today: NaiveDate) -> Result<String, String> {
        let id = || a["id"].as_str().or(a["task"].as_str()).ok_or_else(|| "missing `id`".to_string());
        let keep_mine = !matches!(by, By::Owner | By::Mack { agreed: true }) || crate::turn::in_slice();
        let after = |s: &mut Self, what: String| -> Result<String, String> {
            let (m, k) = s.push(keep_mine)?;
            let mut o = what;
            if !m.is_empty() {
                o.push_str(&format!("; moved after it: {}", m.join(", ")));
            }
            if !k.is_empty() {
                o.push_str(&format!("; NOT moved because they are the owner's: {}", k.join(", ")));
            }
            Ok(o)
        };
        match op {
            "add" => {
                let name = a["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("missing `name`")?;
                if self.tasks.len() >= MAX_TASKS {
                    return Err(format!("a plan holds at most {MAX_TASKS} tasks"));
                }
                let n = self.tasks.iter().filter_map(|t| t.id.strip_prefix('t').and_then(|n| n.parse::<u32>().ok())).max().unwrap_or(0) + 1;
                let owner = if by == By::Owner { "me" } else { "mack" };
                self.tasks.push(PlanTask { id: format!("t{n}"), name: name.into(), start: today, days: 1, owner: owner.into(), percent: 0, milestone: false, deps: vec![], notes: String::new() });
                let i = self.tasks.len() - 1;
                self.apply_fields(i, a)?;
                self.order()?;
                if a["start"].as_str().is_none() {
                    if let Some(e) = self.earliest(i) {
                        self.tasks[i].start = e;
                    }
                }
                let (id, start) = (self.tasks[i].id.clone(), self.tasks[i].start);
                after(self, format!("added {id} `{name}` starting {start}"))
            }
            "update" | "move" => {
                let i = self.idx(id()?)?;
                self.may(i, by)?;
                self.apply_fields(i, a)?;
                let n = self.tasks[i].name.clone();
                after(self, format!("updated `{n}`"))
            }
            "link" | "unlink" => {
                let i = self.idx(id()?)?;
                self.may(i, by)?;
                let d = self.idx(a["after"].as_str().ok_or("missing `after` (the task it waits for)")?)?;
                let did = self.tasks[d].id.clone();
                if op == "unlink" {
                    self.tasks[i].deps.retain(|x| *x != did);
                    return Ok(format!("`{}` no longer waits for `{}`", self.tasks[i].name, self.tasks[d].name));
                }
                if i == d {
                    return Err("a task cannot wait for itself".into());
                }
                if !self.tasks[i].deps.contains(&did) {
                    self.tasks[i].deps.push(did);
                }
                let w = format!("`{}` now waits for `{}`", self.tasks[i].name, self.tasks[d].name);
                after(self, w)
            }
            "remove" => {
                let i = self.idx(id()?)?;
                self.may(i, by)?;
                let t = self.tasks.remove(i);
                for x in &mut self.tasks {
                    x.deps.retain(|d| *d != t.id);
                }
                Ok(format!("removed `{}`", t.name))
            }
            "plan" => after(self, "every task starts after what it waits for".into()),
            other => Err(format!("unknown action `{other}`")),
        }
    }

    pub fn report(&self, today: NaiveDate) -> String {
        let crit = self.critical();
        let names = |f: &dyn Fn(&PlanTask) -> bool| -> String {
            let v: Vec<String> = self.tasks.iter().filter(|t| f(t)).map(|t| format!("{} ({}, {})", t.name, t.id, t.owner)).collect();
            if v.is_empty() { "none".into() } else { v.join(", ") }
        };
        let soon = today + Days::new(7);
        let finish = self.tasks.iter().map(PlanTask::end).max().map(|d| d.to_string()).unwrap_or_else(|| "-".into());
        format!(
            "{}: {} tasks, {} done, all finished by {finish}\nlate: {}\nblocked: {}\nready: {}\ndue within 7 days: {}\ncritical path: {}",
            self.title,
            self.tasks.len(),
            self.tasks.iter().filter(|t| t.done()).count(),
            names(&|t| self.state(t, today) == "late"),
            names(&|t| self.state(t, today) == "blocked"),
            names(&|t| self.state(t, today) == "ready"),
            names(&|t| !t.done() && t.end() > today && t.end() <= soon),
            names(&|t| crit.contains(&t.id)),
        )
    }

    /// A text chart, at most 60 columns of days or weeks.
    pub fn chart(&self, today: NaiveDate) -> String {
        let (Some(a), Some(b)) = (self.tasks.iter().map(|t| t.start).min(), self.tasks.iter().map(PlanTask::end).max()) else { return format!("{}: no tasks yet", self.title) };
        let span = (b - a).num_days().max(1);
        let per = (span + 59) / 60;
        let col = |d: NaiveDate| ((d - a).num_days() / per) as usize;
        let mut o = format!("{} (from {a}, one column = {per} day{})\n", self.title, if per == 1 { "" } else { "s" });
        for t in &self.tasks {
            let mut row = vec!['.'; col(b) + 1];
            if t.days == 0 {
                row[col(t.start)] = '◆';
            } else {
                let (s, e) = (col(t.start), col(t.end() - Days::new(1)));
                let full = ((e - s + 1) * t.percent as usize) / 100;
                for (k, c) in row[s..=e].iter_mut().enumerate() {
                    *c = if k < full { '█' } else { '░' };
                }
            }
            if today >= a && today <= b && row[col(today)] == '.' {
                row[col(today)] = '|';
            }
            o.push_str(&format!("{} {} [{} {}% {}] {}\n", row.iter().collect::<String>(), t.id, t.owner, t.percent, self.state(t, today), t.name));
        }
        o
    }

    /// For the page: the plan with each task's end, state and whether it is on the critical path.
    pub fn view(&self, name: &str, today: NaiveDate) -> Value {
        let crit = self.critical();
        let tasks: Vec<Value> = self
            .tasks
            .iter()
            .map(|t| {
                let mut v = json!(t);
                v["end"] = json!(t.end());
                v["state"] = json!(self.state(t, today));
                v["critical"] = json!(crit.contains(&t.id));
                v
            })
            .collect();
        json!({"name": name, "title": self.title, "today": today, "tasks": tasks})
    }
}

// ── storage ─────────────────────────────────────────────────────────────────

/// One change at a time: the page and Mack may edit the same plan.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn load(c: &ToolCtx, name: &str) -> Result<Plan, String> {
    if !valid_name(name) {
        return Err("a plan name is letters, digits, spaces, `-`, `_` and `.`".into());
    }
    let n = note_by_path(&c.vault, &path(name)).await?.ok_or_else(|| format!("no plan `{name}`"))?;
    let p: Plan = serde_json::from_str(&n.content).map_err(|e| format!("{}: {e}", path(name)))?;
    p.check().map_err(|e| format!("{}: {e}", path(name)))?;
    Ok(p)
}

pub async fn names(c: &ToolCtx) -> Result<Vec<String>, String> {
    let mut v: Vec<String> = c.vault.list_items().await.map_err(|e| e.to_string())?.into_iter().filter_map(|n| n.title.trim_start_matches('/').strip_prefix(DIR).and_then(|r| r.strip_suffix(".json")).map(str::to_string)).filter(|n| valid_name(n)).collect();
    v.sort();
    Ok(v)
}

async fn save(c: &ToolCtx, name: &str, p: &Plan) -> Result<(), String> {
    p.check()?;
    write_note(&c.vault, &path(name), &serde_json::to_string_pretty(p).map_err(|e| e.to_string())?).await.map(|_| ())
}

pub async fn create(c: &ToolCtx, name: &str, title: Option<&str>) -> Result<Plan, String> {
    let _g = LOCK.lock().await;
    if !valid_name(name) {
        return Err("a plan name is letters, digits, spaces, `-`, `_` and `.`".into());
    }
    if note_by_path(&c.vault, &path(name)).await?.is_some() {
        return Err(format!("there is already a plan `{name}`"));
    }
    let p = Plan { title: title.map(str::trim).filter(|t| !t.is_empty()).unwrap_or(name).to_string(), tasks: vec![] };
    save(c, name, &p).await?;
    Ok(p)
}

/// Load, change, check, save. Nothing is written when the change or the result is not valid.
pub async fn change(c: &ToolCtx, name: &str, op: &str, a: &Value, by: By) -> Result<(String, Plan), String> {
    let _g = LOCK.lock().await;
    let mut p = load(c, name).await?;
    let said = p.op(op, a, by, today())?;
    save(c, name, &p).await?;
    Ok((said, p))
}

pub fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

// ── tool ────────────────────────────────────────────────────────────────────

pub struct GanttTool;

#[async_trait]
impl Tool for GanttTool {
    fn name(&self) -> &str {
        "gantt"
    }
    fn description(&self) -> &str {
        "Plans: project timelines with tasks, dates, dependencies and milestones. Actions: projects, create (project, title?), add (project, name, start?, days? or end?, owner?, deps?, milestone?, notes?), update (project, id, any field, percent), link / unlink (project, id, after), remove (project, id), plan (project: push tasks after what they wait for), show (project: text chart), report (project: late, blocked, ready, due soon, critical path), ready (your own tasks that can start). Tasks owned by `me` belong to the user: ask before changing one."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "action":{"type":"string","enum":["projects","create","add","update","link","unlink","remove","plan","show","report","ready"]},
            "project":{"type":"string"},"title":{"type":"string"},"id":{"type":"string","description":"task id such as t3, or its exact name"},"name":{"type":"string"},
            "start":{"type":"string","description":"YYYY-MM-DD"},"end":{"type":"string","description":"last day, YYYY-MM-DD"},"days":{"type":"integer"},
            "owner":{"type":"string","enum":["me","mack"],"description":"me = the user, mack = you"},"percent":{"type":"integer"},"milestone":{"type":"boolean"},
            "deps":{"type":"array","items":{"type":"string"}},"after":{"type":"string","description":"the task it waits for"},"notes":{"type":"string"},
            "owner_agreed":{"type":"boolean","description":"true only when the user agreed in this chat to change their own task"}},"required":["action"]})
    }
    async fn call(&self, a: &Value, c: &ToolCtx) -> Result<String, String> {
        let project = || a["project"].as_str().ok_or_else(|| "missing `project`".to_string());
        match a["action"].as_str().ok_or("missing `action`")? {
            "projects" => {
                let v = names(c).await?;
                Ok(if v.is_empty() { "no plans yet".into() } else { v.join("\n") })
            }
            "create" => create(c, project()?, a["title"].as_str()).await.map(|p| format!("created the plan `{}`", p.title)),
            "show" => load(c, project()?).await.map(|p| p.chart(today())),
            "report" => load(c, project()?).await.map(|p| p.report(today())),
            "ready" => {
                let mut o = Vec::new();
                for n in names(c).await? {
                    match load(c, &n).await {
                        Ok(p) => o.extend(p.ready_for_mack(today()).iter().map(|t| format!("{n}: {} {} (from {})", t.id, t.name, t.start))),
                        Err(e) => o.push(format!("{n}: cannot be read: {e}")),
                    }
                }
                Ok(if o.is_empty() { "nothing of yours is ready".into() } else { o.join("\n") })
            }
            op => change(c, project()?, op, a, By::Mack { agreed: a["owner_agreed"].as_bool().unwrap_or(false) }).await.map(|(s, _)| s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    const T: &str = "2027-01-04";
    fn plan() -> Plan {
        let mut p = Plan { title: "Boat".into(), tasks: vec![] };
        for a in [
            json!({"name":"Haul out","start":T,"days":2}),
            json!({"name":"Sand","days":3,"deps":["Haul out"]}),
            json!({"name":"Order paint","start":T,"days":1,"owner":"mack"}),
            json!({"name":"Paint","days":2,"deps":["Sand","Order paint"]}),
            json!({"name":"Launch","milestone":true,"deps":["Paint"]}),
        ] {
            p.op("add", &a, By::Owner, d(T)).unwrap();
        }
        p.check().unwrap();
        p
    }

    #[test]
    fn tasks_start_after_what_they_wait_for() {
        let p = plan();
        let s: Vec<String> = p.tasks.iter().map(|t| t.start.to_string()).collect();
        assert_eq!(s, ["2027-01-04", "2027-01-06", "2027-01-04", "2027-01-09", "2027-01-11"]);
        assert_eq!(p.tasks[4].days, 0);
    }

    #[test]
    fn moving_pushes_later_never_earlier() {
        let mut p = plan();
        let m = p.op("update", &json!({"id":"t1","start":"2027-01-06"}), By::Owner, d(T)).unwrap();
        assert!(m.contains("Sand") && m.contains("Launch"), "{m}");
        assert_eq!(p.tasks[4].start, d("2027-01-13"));
        p.op("update", &json!({"id":"t1","start":T}), By::Owner, d(T)).unwrap();
        assert_eq!(p.tasks[1].start, d("2027-01-08"), "moving back leaves the others where they are");
    }

    #[test]
    fn end_is_the_last_day() {
        let mut p = plan();
        p.op("update", &json!({"id":"t3","start":T,"end":"2027-01-06"}), By::Owner, d(T)).unwrap();
        assert_eq!(p.tasks[2].days, 3);
        assert!(p.op("update", &json!({"id":"t3","end":"2027-01-01"}), By::Owner, d(T)).is_err());
    }

    #[test]
    fn critical_path_and_states() {
        let mut p = plan();
        let c = p.critical();
        assert!(["t1", "t2", "t4", "t5"].iter().all(|i| c.contains(*i)) && !c.contains("t3"), "{c:?}");
        let st = |p: &Plan, i: usize, day: &str| p.state(&p.tasks[i], d(day));
        assert_eq!(st(&p, 0, T), "ready");
        assert_eq!(st(&p, 1, T), "blocked");
        assert_eq!(st(&p, 0, "2027-01-05"), "ready", "the last day is not late");
        assert_eq!(st(&p, 0, "2027-01-06"), "late");
        assert_eq!(p.ready_for_mack(d(T)).len(), 1);
        p.tasks[0].percent = 100;
        assert_eq!(st(&p, 1, T), "waiting");
        assert!(p.report(d("2027-01-06")).contains("late: Order paint"));
        assert!(p.chart(d(T)).contains('◆'));
    }

    #[test]
    fn circles_and_bad_files_are_refused() {
        let mut p = plan();
        assert!(p.op("link", &json!({"id":"t1","after":"t5"}), By::Owner, d(T)).unwrap_err().contains("circle"));
        let mut p = plan();
        assert!(p.op("link", &json!({"id":"t1","after":"t1"}), By::Owner, d(T)).is_err());
        p.tasks[0].deps.push("ghost".into());
        assert!(p.check().unwrap_err().contains("ghost"));
        for n in ["../x", "a/b", "", " a", ".hidden"] {
            assert!(!valid_name(n), "{n}");
        }
    }

    #[test]
    fn the_owners_tasks_are_theirs() {
        let mut p = plan();
        let no = By::Mack { agreed: false };
        assert!(p.op("update", &json!({"id":"t1","percent":50}), no, d(T)).unwrap_err().contains("Ask them first"));
        assert!(p.op("remove", &json!({"id":"t1"}), no, d(T)).is_err());
        assert!(p.op("update", &json!({"id":"t1","percent":50}), By::Mack { agreed: true }, d(T)).is_ok());
        // Mack's own task may slip, but it does not drag the owner's along.
        let m = p.op("update", &json!({"id":"t3","days":20}), no, d(T)).unwrap();
        assert!(m.contains("NOT moved") && m.contains("Paint"), "{m}");
        assert_eq!(p.tasks[3].start, d("2027-01-09"));
    }

    #[test]
    fn removing_a_task_frees_the_ones_waiting() {
        let mut p = plan();
        p.op("remove", &json!({"id":"t2"}), By::Owner, d(T)).unwrap();
        p.check().unwrap();
        assert_eq!(p.tasks.iter().find(|t| t.id == "t4").unwrap().deps, ["t3"]);
    }
}
