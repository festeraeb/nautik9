//! NautiK9 agent: Jade Vault's agent abilities, rewritten in Rust for the NautiK9 server.
//!
//! Design follows Jade Vault (MIT, lucky-edgelord/jade-vault v2.20.0) docs for intent; no Jade
//! source is copied. Vault paths keep Jade's names (`Jade/Memory.md`, `Jade/SOUL.md`,
//! `AGENTS.md`, `Jade/SYSTEM.md`, `Jade/skills/<name>/SKILL.md`); in NautiK9 a note's path is
//! its title.
//!
//! - [`store`]: chat sessions and the trajectory log (SQLite + JSONL).
//! - [`tools`]: the tool registry and the tools (notes, memory, web, http, chat history, skills).
//! - [`agent`]: steering, context guard and the tool-calling loop (with `delegate`).
//! - [`schedule`]: cron-style schedules, `Jade/crontab`, the heartbeat and their runner.
//! - [`memory`]: embeddings client, SQLite vector/FTS5 index, hybrid search, the `embeddings` tool.
//! - [`journal`]: daily notes that summarise earlier chats.
//! - [`sandbox`]: the opt-in `sandbox` tool (shell/Python/Node with limits). [`script`]: note scripts
//!   (`jade.*` in JavaScript). [`template`]: template notes. [`tot`]: the tree-of-thought reasoner.
//! - [`playbook`], [`playbook_ext`]: Jade-style Playbooks (deterministic JSON task lists run through the tools).
//! - [`flow`]: triggers (schedule, webhook, note_changed, sms_received) that fire approved playbooks or prompts.
//! - [`knowledge`]: facts, rules and a Datalog reasoner whose answers are proven, contradicted or unknown.
//! - [`turn`]: what one turn may do (queue permissions, stop, the routed model).
//! - [`queue`]: the three-tier task queue and autonomous mode. [`gantt`]: Plans (project timelines).
//! - [`router`]: `decide` and the model router. [`loci`]: the vault map. [`lisp`]: Jade Lisp.
//! - [`html2md`]: page HTML to Markdown for `web_fetch`.

pub mod agent;
pub mod flow;
pub mod html2md;
pub mod schedule;
pub mod journal;
pub mod knowledge;
pub mod memory;
pub mod playbook;
pub mod sandbox;
pub mod script;
pub mod template;
pub mod tot;
pub mod playbook_ext;
pub mod store;
pub mod tools;
pub mod turn;
pub mod queue;
pub mod gantt;
pub mod router;
pub mod loci;
pub mod lisp;

pub use agent::{mack_intro, Agent, AgentConfig, ChatVoice, Theme, TurnResult, voice_line};
