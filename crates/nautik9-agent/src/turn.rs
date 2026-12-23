//! What the turn that is running now may do. Carried by a task-local, so it reaches everything the
//! turn starts (tools, `delegate`, playbooks, scripts, Lisp) without each of them knowing about it.
//!
//! A normal chat turn has no slice: the owner is there and asked for it. A queue slice runs while
//! nobody is watching, so its tools are an ALLOW list ([`FREE_TOOLS`]); any other tool, present or
//! future (every MCP tool too), stops with "waiting for the owner" and is recorded, and the queue
//! shows Allow / Deny. Notes that steer Mack or start things by themselves ([`STEERING`]) need the
//! same permission, otherwise a slice could write itself an unguarded turn into `Jade/crontab`.

use async_trait::async_trait;
use nautik9_lemonade::ChatOpts;
use serde_json::Value;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::tools::{note_by_path, Tool, ToolCtx};

/// Tools a slice may use without asking: the vault, looking things up, and its own planning.
/// `web_fetch` is not here: an address can carry note text out. (`delegate` is the agent loop itself:
/// its helper gets the same checks on every tool and spends the same step budget.)
pub const FREE_TOOLS: &[&str] = &[
    "search", "read", "list", "write", "edit", "memory", "weather", "web_search", "chat_history", "skill", "knowledge", "embeddings", "template", "sched", "gantt", "vault_map", "decide",
];

/// Notes whose text becomes instructions or runs by itself.
const STEERING: &[&str] = &["AGENTS.md", "Jade/AGENTS.md", "Jade/SYSTEM.md", "Jade/SOUL.md", "Jade/HEARTBEAT.md", "Jade/crontab"];
const STEERING_DIRS: &[&str] = &["Jade/skills/", "Jade/Playbooks/", "Jade/Flows/", "Scripts/", "Templates/"];

#[derive(Default)]
pub struct Slice {
    /// Tools the owner allowed for this task.
    pub allowed: BTreeSet<String>,
    /// Tools the owner refused for this task.
    pub denied: BTreeSet<String>,
    /// Refused calls of this slice: what the owner is asked about.
    pub asked: Mutex<BTreeSet<String>>,
    pub stop: AtomicBool,
    pub steps: AtomicUsize,
    /// Model calls this slice may make at most, `delegate` included.
    pub max_steps: usize,
}

#[derive(Default, Clone)]
pub struct Turn {
    pub slice: Option<Arc<Slice>>,
    pub route: Option<(String, Option<String>)>,
    pub skip_offline: bool,
}

tokio::task_local! { static TURN: Turn; }

pub async fn scope<F: Future>(t: Turn, f: F) -> F::Output {
    TURN.scope(t, f).await
}

/// For blocking threads: carry the caller's turn over (see [`current`]).
pub fn sync_scope<T>(t: Turn, f: impl FnOnce() -> T) -> T {
    TURN.sync_scope(t, f)
}

pub fn current() -> Turn {
    TURN.try_with(|t| t.clone()).unwrap_or_default()
}

pub fn chat_opts() -> ChatOpts {
    let t = current();
    ChatOpts { route: t.route, skip_offline: t.skip_offline, ..Default::default() }
}

/// Before each model call: count it, and end the slice when the owner pressed Stop or it is used up.
pub fn before_step() -> Result<(), String> {
    let Some(s) = current().slice else { return Ok(()) };
    if s.stop.load(Ordering::Relaxed) {
        return Err("stopped by the owner".into());
    }
    if s.steps.load(Ordering::Relaxed) >= s.max_steps {
        return Err("the slice's model calls are used up".into());
    }
    s.steps.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn last_call_note() -> &'static str {
    if current().slice.is_some() {
        " End with the STATUS line."
    } else {
        ""
    }
}

pub fn in_slice() -> bool {
    current().slice.is_some()
}

fn permit(s: &Slice, what: &str) -> Result<(), String> {
    if s.allowed.contains(what) {
        return Ok(());
    }
    if s.denied.contains(what) {
        return Err(format!("the owner said no to `{what}` for this task; do it another way or finish as blocked"));
    }
    s.asked.lock().unwrap().insert(what.to_string());
    Err(format!("`{what}` needs the owner's permission; they have been asked. Do what you can without it, or end with STATUS: blocked: waiting for permission to use {what}"))
}

fn steering(title: &str) -> bool {
    let t = title.trim_start_matches('/');
    STEERING.iter().any(|x| t.eq_ignore_ascii_case(x)) || STEERING_DIRS.iter().any(|d| t.get(..d.len()).is_some_and(|h| h.eq_ignore_ascii_case(d)))
}

struct Guarded {
    inner: Arc<dyn Tool>,
    slice: Arc<Slice>,
}

/// The tool as this turn may use it: itself in a chat turn, checked on every call in a slice.
pub fn guard(t: Arc<dyn Tool>) -> Arc<dyn Tool> {
    match current().slice {
        Some(slice) => Arc::new(Guarded { inner: t, slice }),
        None => t,
    }
}

#[async_trait]
impl Tool for Guarded {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }
    fn owner_only(&self) -> bool {
        self.inner.owner_only()
    }
    fn parallel(&self) -> bool {
        self.inner.parallel()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    async fn call(&self, a: &Value, c: &ToolCtx) -> Result<String, String> {
        if self.slice.stop.load(Ordering::Relaxed) {
            return Err("stopped by the owner".into());
        }
        let name = self.inner.name();
        if !FREE_TOOLS.contains(&name) {
            permit(&self.slice, name)?;
        }
        if ["write", "edit", "template"].contains(&name) {
            for k in ["path", "title"] {
                let Some(p) = a[k].as_str().map(str::trim) else { continue };
                // A note can also be named by its id: look at the title it really has.
                let title = note_by_path(&c.vault, p).await?.map(|n| n.title).unwrap_or_else(|| p.to_string());
                if steering(&title) || steering(p) {
                    permit(&self.slice, &format!("write {}", title.trim_start_matches('/')))?;
                }
            }
        }
        self.inner.call(a, c).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_notes_are_recognised() {
        for t in ["Jade/crontab", "/Jade/crontab", "jade/CRONTAB", "AGENTS.md", "Jade/skills/x/SKILL.md", "Jade/Flows/a.json", "Scripts/a.md"] {
            assert!(steering(t), "{t}");
        }
        for t in ["Notes/crontab ideas", "Jade/Memory.md", "Jade/Projects/a.json", "é"] {
            assert!(!steering(t), "{t}");
        }
    }

    #[test]
    fn nothing_that_reaches_out_is_free() {
        for t in ["http_request", "web_fetch", "schedule", "sandbox", "script", "playbook", "lisp"] {
            assert!(!FREE_TOOLS.contains(&t), "{t}");
        }
    }
}
