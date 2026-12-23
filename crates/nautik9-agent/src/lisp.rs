//! Jade Lisp: a small Lisp in the style of Scheme and Clojure, for rules, little languages (DSLs) and
//! scripts that string tools together. Written for NautiK9; the language follows Jade Vault's
//! `docs/jade-lisp.md` (2.26), no Jade source is used. JavaScript, flows, the shell and LiteRT are not
//! reachable from it (use `tool/NAME`).
//!
//! Limits, so that a program written by a model cannot hang or fill the phone: every step costs fuel,
//! a wall clock is checked while running, live list cells are counted, data nests at most 1000 deep,
//! calls nest at most 10000 deep on a thread with its own large stack. None of these can be caught by
//! `try`. A program run with `dsl-run` has its own fuel and sees only the words it was given plus the
//! pure builtins.
//!
//! Read-only tools can always be called; other tools, `jade/ask` and `jade/decide` need
//! `scripts.tools` in agent.json, changing notes or the store needs `scripts.write`. A program can
//! not call `lisp`, `script` or `delegate`.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak as RcWeak};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::agent::Agent;
use crate::script::ScriptConfig;
use crate::tools::{note_by_path, Tool, ToolCtx};

const MAX_NEST: u32 = 1000;
const MAX_CALLS: u32 = 10_000;
const STACK: usize = 256 << 20;
const MAX_CELLS: usize = 3_000_000;
const MAX_STR: usize = 1 << 20;
const MAX_OUT: usize = 64 << 10;
pub const DEFAULT_FUEL: u64 = 2_000_000;
pub const MAX_FUEL: u64 = 10_000_000;
const CLOCK: Duration = Duration::from_secs(60);

// ── values ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
enum V {
    Nil,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Sym(Rc<str>),
    Key(Rc<str>),
    /// The items from an offset on, so `rest` does not copy.
    List(Rc<Items>, u32),
    Map(Rc<Table>),
    Fun(Rc<Closure>),
    Macro(Rc<Closure>),
    Prim(&'static Prim),
    Tool(Rc<str>),
}

struct Items {
    v: Vec<V>,
    depth: u32,
    line: u32,
    /// Written with `[ ]`: evaluates to a list of its values.
    bracket: bool,
}

struct Table {
    m: BTreeMap<K, V>,
    depth: u32,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum K {
    Bool(bool),
    /// f64 bits arranged so that they order like the numbers.
    Num(i64),
    Key(Rc<str>),
    Sym(Rc<str>),
    Str(Rc<str>),
}

struct Closure {
    name: Option<Rc<str>>,
    params: Vec<Rc<str>>,
    rest: Option<Rc<str>>,
    body: Vec<V>,
    env: Rc<Env>,
}

struct Env {
    vars: RefCell<Vec<(Rc<str>, V)>>,
    /// Only the outermost frame uses this.
    top: RefCell<HashMap<Rc<str>, V>>,
    parent: Option<Rc<Env>>,
    /// Outermost frame of a sandbox: no builtin that reaches outside.
    pure: bool,
    tracked: Cell<bool>,
}

thread_local! {
    static CELLS: Cell<usize> = const { Cell::new(0) };
    static TRASH: RefCell<(bool, Vec<Dead>)> = const { RefCell::new((false, Vec::new())) };
}
type Dead = (Vec<(Rc<str>, V)>, HashMap<Rc<str>, V>, Option<Rc<Env>>);

fn cells(add: usize, sub: usize) {
    let _ = CELLS.try_with(|c| c.set((c.get() + add).saturating_sub(sub)));
}

impl Drop for Items {
    fn drop(&mut self) {
        cells(0, self.v.len() + 2);
    }
}
impl Drop for Table {
    fn drop(&mut self) {
        cells(0, self.m.len() * 3 + 2);
    }
}

/// Frames can chain without bound (a closure around a closure around ...), so what a dead frame held
/// is dropped from a queue instead of recursively. Lists and maps nest at most [`MAX_NEST`] deep.
impl Drop for Env {
    fn drop(&mut self) {
        cells(0, 8);
        let dead: Dead = (std::mem::take(self.vars.get_mut()), std::mem::take(self.top.get_mut()), self.parent.take());
        let mut dead = Some(dead);
        let first = TRASH.try_with(|t| {
            let mut t = t.borrow_mut();
            t.1.push(dead.take().unwrap());
            !std::mem::replace(&mut t.0, true)
        });
        if first == Ok(true) {
            while let Some(d) = TRASH.with(|t| {
                let mut t = t.borrow_mut();
                let d = t.1.pop();
                t.0 = d.is_some();
                d
            }) {
                drop(d);
            }
        }
    }
}

impl Env {
    fn make(parent: Option<Rc<Env>>, pure: bool) -> Env {
        cells(8, 0);
        Env { vars: Default::default(), top: Default::default(), parent, pure, tracked: Cell::new(false) }
    }
    fn child(parent: &Rc<Env>) -> Env {
        Env::make(Some(parent.clone()), false)
    }
    fn root(pure: bool) -> Rc<Env> {
        Rc::new(Env::make(None, pure))
    }
    fn top_of(self: &Rc<Env>) -> Rc<Env> {
        let mut e = self;
        while let Some(p) = &e.parent {
            e = p;
        }
        e.clone()
    }
    fn get(&self, n: &str) -> Option<V> {
        let mut e = self;
        loop {
            if let Some((_, v)) = e.vars.borrow().iter().rev().find(|(k, _)| &**k == n) {
                return Some(v.clone());
            }
            match &e.parent {
                Some(p) => e = p,
                None => {
                    if let Some(v) = e.top.borrow().get(n) {
                        return Some(v.clone());
                    }
                    if !e.pure {
                        if let Some(t) = n.strip_prefix("tool/").filter(|t| !t.is_empty()) {
                            return Some(V::Tool(t.into()));
                        }
                    }
                    return prim(n).filter(|p| !(e.pure && p.host)).map(V::Prim);
                }
            }
        }
    }
    fn def(&self, n: Rc<str>, v: V) {
        // The old value is dropped after the borrow ends.
        let _old = if self.parent.is_none() {
            self.top.borrow_mut().insert(n, v)
        } else {
            let mut vars = self.vars.borrow_mut();
            match vars.iter_mut().find(|(k, _)| *k == n) {
                Some(x) => Some(std::mem::replace(&mut x.1, v)),
                None => {
                    vars.push((n, v));
                    None
                }
            }
        };
    }
    fn set(&self, n: &str, v: V) -> bool {
        let mut e = self;
        loop {
            let slot = {
                let mut vars = e.vars.borrow_mut();
                let mut top = e.top.borrow_mut();
                let x = vars.iter_mut().rev().find(|(k, _)| &**k == n).map(|(_, x)| x).or_else(|| top.get_mut(n));
                x.map(|x| std::mem::replace(x, v.clone()))
            };
            if slot.is_some() {
                return true;
            }
            match &e.parent {
                Some(p) => e = p,
                None => return false,
            }
        }
    }
}

enum E {
    /// A limit: cannot be caught.
    Stop(String),
    Raise(V, u32),
}
type R<T = V> = Result<T, E>;

fn err<T>(m: impl Into<String>) -> R<T> {
    Err(E::Raise(V::Str(m.into().into()), 0))
}

fn num_key(f: f64) -> i64 {
    let b = (if f == 0.0 { 0.0 } else { f }).to_bits() as i64;
    b ^ (((b >> 63) as u64) >> 1) as i64
}
fn key_num(k: i64) -> f64 {
    f64::from_bits((k ^ (((k >> 63) as u64) >> 1) as i64) as u64)
}

impl K {
    fn of(v: &V) -> R<K> {
        Ok(match v {
            V::Bool(b) => K::Bool(*b),
            V::Num(n) => K::Num(num_key(*n)),
            V::Str(s) => K::Str(s.clone()),
            V::Key(s) => K::Key(s.clone()),
            V::Sym(s) => K::Sym(s.clone()),
            _ => return err(format!("a map key must be a keyword, string, number or symbol, not {}", kind(v))),
        })
    }
    fn v(&self) -> V {
        match self {
            K::Bool(b) => V::Bool(*b),
            K::Num(n) => V::Num(key_num(*n)),
            K::Str(s) => V::Str(s.clone()),
            K::Key(s) => V::Key(s.clone()),
            K::Sym(s) => V::Sym(s.clone()),
        }
    }
}

fn kind(v: &V) -> &'static str {
    match v {
        V::Nil => "nil",
        V::Bool(_) => "a boolean",
        V::Num(_) => "a number",
        V::Str(_) => "a string",
        V::Sym(_) => "a symbol",
        V::Key(_) => "a keyword",
        V::List(..) => "a list",
        V::Map(_) => "a map",
        V::Macro(_) => "a macro",
        V::Fun(_) | V::Prim(_) | V::Tool(_) => "a function",
    }
}

impl V {
    fn yes(&self) -> bool {
        !matches!(self, V::Nil | V::Bool(false))
    }
    fn depth(&self) -> u32 {
        match self {
            V::List(l, _) => l.depth,
            V::Map(m) => m.depth,
            _ => 0,
        }
    }
    fn items(&self) -> Option<&[V]> {
        match self {
            V::List(l, s) => Some(&l.v[*s as usize..]),
            V::Nil => Some(&[]),
            _ => None,
        }
    }
    fn sym(&self) -> Option<&Rc<str>> {
        match self {
            V::Sym(s) => Some(s),
            _ => None,
        }
    }
    fn is_sym(&self, n: &str) -> bool {
        self.sym().is_some_and(|s| &**s == n)
    }
    fn head_is(&self, n: &str) -> bool {
        matches!(self, V::List(..)) && self.items().and_then(|i| i.first()).is_some_and(|h| h.is_sym(n))
    }
    fn bracket(&self) -> bool {
        matches!(self, V::List(l, _) if l.bracket)
    }
}

fn mk(v: Vec<V>, line: u32, bracket: bool) -> R {
    let depth = v.iter().map(V::depth).max().unwrap_or(0) + 1;
    if depth > MAX_NEST {
        return Err(E::Stop(format!("data nested more than {MAX_NEST} deep")));
    }
    cells(v.len() + 2, 0);
    let l = V::List(Rc::new(Items { v, depth, line, bracket }), 0);
    if CELLS.with(Cell::get) > MAX_CELLS {
        return Err(E::Stop("out of memory: too much data at once".into()));
    }
    Ok(l)
}
fn list(v: Vec<V>) -> R {
    mk(v, 0, false)
}
fn map(m: BTreeMap<K, V>) -> R {
    let depth = m.values().map(V::depth).max().unwrap_or(0) + 1;
    if depth > MAX_NEST {
        return Err(E::Stop(format!("data nested more than {MAX_NEST} deep")));
    }
    cells(m.len() * 3 + 2, 0);
    let t = V::Map(Rc::new(Table { m, depth }));
    if CELLS.with(Cell::get) > MAX_CELLS {
        return Err(E::Stop("out of memory: too much data at once".into()));
    }
    Ok(t)
}
fn st(s: impl Into<Rc<str>>) -> V {
    V::Str(s.into())
}

// ── reader ──────────────────────────────────────────────────────────────────

struct Reader<'a> {
    s: &'a [u8],
    t: &'a str,
    i: usize,
    line: u32,
    depth: u32,
}

impl Reader<'_> {
    fn fail<T>(&self, m: &str) -> R<T> {
        Err(E::Raise(st(m), self.line))
    }
    fn space(&mut self) {
        while let Some(&c) = self.s.get(self.i) {
            match c {
                b'\n' => self.line += 1,
                b';' => {
                    while self.s.get(self.i).is_some_and(|c| *c != b'\n') {
                        self.i += 1;
                    }
                    continue;
                }
                b' ' | b'\t' | b'\r' => {}
                b',' if self.s.get(self.i + 1).is_none_or(|c| c.is_ascii_whitespace()) => {}
                _ => return,
            }
            self.i += 1;
        }
    }
    fn all(&mut self) -> R<Vec<V>> {
        let mut o = vec![];
        loop {
            self.space();
            if self.i >= self.s.len() {
                return Ok(o);
            }
            o.push(self.one()?);
        }
    }
    fn until(&mut self, end: u8, open: u32) -> R<Vec<V>> {
        let mut o = vec![];
        loop {
            self.space();
            match self.s.get(self.i) {
                None => return Err(E::Raise(st(format!("the bracket opened on line {open} is never closed")), self.line)),
                Some(c) if *c == end => {
                    self.i += 1;
                    return Ok(o);
                }
                Some(_) => o.push(self.one()?),
            }
        }
    }
    fn one(&mut self) -> R {
        self.depth += 1;
        if self.depth > MAX_NEST {
            return Err(E::Stop(format!("the program nests more than {MAX_NEST} deep")));
        }
        let r = self.one_();
        self.depth -= 1;
        r
    }
    fn one_(&mut self) -> R {
        self.space();
        let line = self.line;
        let Some(&c) = self.s.get(self.i) else { return self.fail("the program ends too early") };
        self.i += 1;
        let wrap = |r: &mut Self, n: &str| {
            let x = r.one()?;
            mk(vec![V::Sym(n.into()), x], line, false)
        };
        match c {
            b'(' => mk(self.until(b')', line)?, line, false),
            b'[' => mk(self.until(b']', line)?, line, true),
            b'{' => {
                let v = self.until(b'}', line)?;
                if v.len() % 2 != 0 {
                    return Err(E::Raise(st("a map needs a value for every key"), line));
                }
                let mut m = BTreeMap::new();
                for p in v.chunks(2) {
                    m.insert(K::of(&p[0])?, p[1].clone());
                }
                map(m)
            }
            b')' | b']' | b'}' => self.fail(&format!("`{}` without an opening bracket", c as char)),
            b'\'' => wrap(self, "quote"),
            b'`' => wrap(self, "quasiquote"),
            b',' if self.s.get(self.i) == Some(&b'@') => {
                self.i += 1;
                wrap(self, "unquote-splicing")
            }
            b',' => wrap(self, "unquote"),
            b'"' => {
                let mut o = String::new();
                loop {
                    let Some(ch) = self.t[self.i..].chars().next() else { return Err(E::Raise(st(format!("the string opened on line {line} is never closed")), self.line)) };
                    self.i += ch.len_utf8();
                    match ch {
                        '"' => return Ok(st(o)),
                        '\n' => {
                            self.line += 1;
                            o.push('\n');
                        }
                        '\\' => {
                            let Some(n) = self.t[self.i..].chars().next() else { continue };
                            self.i += n.len_utf8();
                            match n {
                                'n' => o.push('\n'),
                                't' => o.push('\t'),
                                'r' => o.push('\r'),
                                '\n' => {
                                    self.line += 1;
                                    o.push('\n');
                                }
                                x => o.push(x),
                            }
                        }
                        x => o.push(x),
                    }
                }
            }
            _ => {
                let from = self.i - 1;
                while self.s.get(self.i).is_some_and(|c| !c.is_ascii_whitespace() && !b"()[]{}\"';`,".contains(c)) {
                    self.i += 1;
                }
                let t = &self.t[from..self.i];
                Ok(match t {
                    "nil" => V::Nil,
                    "#t" | "true" => V::Bool(true),
                    "#f" | "false" => V::Bool(false),
                    _ if t.len() > 1 && t.starts_with(':') => V::Key(t[1..].into()),
                    _ => match t.parse::<f64>() {
                        Ok(n) if n.is_finite() && t.bytes().any(|c| c.is_ascii_digit()) => V::Num(n),
                        _ => V::Sym(t.into()),
                    },
                })
            }
        }
    }
}

fn read_all(t: &str) -> R<Vec<V>> {
    Reader { s: t.as_bytes(), t, i: 0, line: 1, depth: 0 }.all()
}

// ── printer ─────────────────────────────────────────────────────────────────

fn show(v: &V, quote: bool) -> R<String> {
    let mut o = String::new();
    put(v, quote, &mut o)?;
    Ok(o)
}

fn put(v: &V, quote: bool, o: &mut String) -> R<()> {
    if o.len() > MAX_STR {
        return err("too long to turn into text");
    }
    match v {
        V::Nil => o.push_str("nil"),
        V::Bool(b) => o.push_str(if *b { "#t" } else { "#f" }),
        V::Num(n) => o.push_str(&n.to_string()),
        V::Str(s) if quote => o.push_str(&json!(&**s).to_string()),
        V::Str(s) | V::Sym(s) => o.push_str(s),
        V::Key(s) => {
            o.push(':');
            o.push_str(s);
        }
        V::List(l, _) => {
            o.push(if l.bracket { '[' } else { '(' });
            for (i, x) in v.items().unwrap_or(&[]).iter().enumerate() {
                if i > 0 {
                    o.push(' ');
                }
                put(x, true, o)?;
            }
            o.push(if l.bracket { ']' } else { ')' });
        }
        V::Map(m) => {
            o.push('{');
            for (i, (k, x)) in m.m.iter().enumerate() {
                if i > 0 {
                    o.push(' ');
                }
                put(&k.v(), true, o)?;
                o.push(' ');
                put(x, true, o)?;
            }
            o.push('}');
        }
        V::Fun(c) => o.push_str(&format!("<function{}>", c.name.as_ref().map(|n| format!(" {n}")).unwrap_or_default())),
        V::Macro(_) => o.push_str("<macro>"),
        V::Prim(p) => o.push_str(&format!("<function {}>", p.name)),
        V::Tool(t) => o.push_str(&format!("<tool {t}>")),
    }
    Ok(())
}

fn to_json(v: &V, left: &mut usize) -> R<Value> {
    *left = left.checked_sub(1).ok_or_else(|| E::Raise(st("too much data to turn into JSON"), 0))?;
    Ok(match v {
        V::Nil => Value::Null,
        V::Bool(b) => json!(b),
        V::Num(n) if n.fract() == 0.0 && n.abs() < 9e15 => json!(*n as i64),
        V::Num(n) => json!(n),
        V::Str(s) | V::Sym(s) | V::Key(s) => {
            *left = left.saturating_sub(s.len() / 8);
            json!(&**s)
        }
        V::List(..) => Value::Array(v.items().unwrap_or(&[]).iter().map(|x| to_json(x, left)).collect::<R<_>>()?),
        V::Map(m) => Value::Object(m.m.iter().map(|(k, x)| Ok((show(&k.v(), false)?.trim_start_matches(':').to_string(), to_json(x, left)?))).collect::<R<_>>()?),
        _ => return err(format!("{} cannot be turned into JSON", kind(v))),
    })
}

fn from_json(v: &Value) -> R {
    Ok(match v {
        Value::Null => V::Nil,
        Value::Bool(b) => V::Bool(*b),
        Value::Number(n) => V::Num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => st(s.as_str()),
        Value::Array(a) => list(a.iter().map(from_json).collect::<R<_>>()?)?,
        Value::Object(o) => map(o.iter().map(|(k, x)| Ok((K::Key(k.as_str().into()), from_json(x)?))).collect::<R<_>>()?)?,
    })
}

// ── evaluator ───────────────────────────────────────────────────────────────

/// What a program can reach outside itself.
trait Host {
    fn call(&self, op: &str, a: Value) -> Result<Value, String>;
    fn stopped(&self) -> bool {
        false
    }
}

struct Lisp {
    fuel: u64,
    tick: u32,
    calls: u32,
    deadline: Instant,
    out: String,
    cut: bool,
    gensym: u64,
    host: Option<Box<dyn Host>>,
    /// Frames caught by a closure: these can form cycles, which are cut at the end.
    caught: Vec<RcWeak<Env>>,
    sweep: usize,
}

enum Next {
    Val(V),
    Go(V, Rc<Env>),
}

impl Lisp {
    fn new(fuel: u64, host: Option<Box<dyn Host>>) -> Self {
        Lisp { fuel, tick: 0, calls: 0, deadline: Instant::now() + CLOCK, out: String::new(), cut: false, gensym: 0, host, caught: vec![], sweep: 4096 }
    }

    fn burn(&mut self, n: usize) -> R<()> {
        self.fuel = match self.fuel.checked_sub(n as u64) {
            Some(f) => f,
            None => {
                self.fuel = 0;
                return Err(E::Stop("out of fuel: the program took too many steps".into()));
            }
        };
        self.tick += 1;
        if self.tick & 1023 == 0 || n > 4096 {
            if Instant::now() > self.deadline {
                return Err(E::Stop("out of time".into()));
            }
            if self.host.as_ref().is_some_and(|h| h.stopped()) {
                return Err(E::Stop("stopped by the owner".into()));
            }
            if CELLS.with(Cell::get) > MAX_CELLS {
                return Err(E::Stop("out of memory: too much data at once".into()));
            }
        }
        Ok(())
    }

    /// Make a list and pay for its length.
    fn list(&mut self, v: Vec<V>) -> R {
        self.burn(v.len() / 16)?;
        list(v)
    }
    fn text(&mut self, s: String) -> R {
        self.burn(s.len() / 16)?;
        if s.len() > MAX_STR {
            return err("the text is longer than 1 MB");
        }
        Ok(st(s))
    }

    fn catch_env(&mut self, e: &Rc<Env>) {
        if !e.tracked.replace(true) {
            if self.caught.len() >= self.sweep {
                self.caught.retain(|w| w.strong_count() > 0);
                self.sweep = (self.caught.len() * 2).max(4096);
            }
            self.caught.push(Rc::downgrade(e));
        }
    }

    fn eval(&mut self, x: &V, env: &Rc<Env>) -> R {
        self.calls += 1;
        if self.calls > MAX_CALLS {
            self.calls -= 1;
            return Err(E::Stop(format!("calls nested more than {MAX_CALLS} deep (use a loop or a tail call)")));
        }
        let r = self.eval_loop(x.clone(), env.clone());
        self.calls -= 1;
        r
    }

    fn eval_loop(&mut self, mut x: V, mut env: Rc<Env>) -> R {
        loop {
            self.burn(1)?;
            let line = match &x {
                V::Sym(s) => return env.get(s).map_or_else(|| err(format!("`{s}` is not defined")), Ok),
                V::Map(m) => {
                    let mut o = BTreeMap::new();
                    for (k, v) in &m.m {
                        o.insert(k.clone(), self.eval(v, &env)?);
                    }
                    return map(o);
                }
                V::List(l, _) => l.line,
                _ => return Ok(x),
            };
            match self.step(&x, &env) {
                Ok(Next::Val(v)) => return Ok(v),
                Ok(Next::Go(a, b)) => (x, env) = (a, b),
                Err(E::Raise(v, 0)) => return Err(E::Raise(v, line)),
                Err(e) => return Err(e),
            }
        }
    }

    /// All but the last form of a body; the last one is the tail.
    fn body(&mut self, b: &[V], env: &Rc<Env>) -> R<Next> {
        let Some((last, first)) = b.split_last() else { return Ok(Next::Val(V::Nil)) };
        for x in first {
            self.eval(x, env)?;
        }
        Ok(Next::Go(last.clone(), env.clone()))
    }

    fn block(&mut self, b: &[V], env: &Rc<Env>) -> R {
        let mut r = V::Nil;
        for x in b {
            r = self.eval(x, env)?;
        }
        Ok(r)
    }

    fn closure(&mut self, name: Option<Rc<str>>, params: &V, body: &[V], env: &Rc<Env>) -> R<Closure> {
        let (mut ps, mut rest) = (vec![], None);
        match params {
            V::Sym(s) => rest = Some(s.clone()),
            _ => {
                let mut it = params.items().ok_or_else(|| E::Raise(st("the parameters must be a list"), 0))?.iter();
                while let Some(p) = it.next() {
                    let s = p.sym().ok_or_else(|| E::Raise(st("a parameter must be a name"), 0))?;
                    if &**s == "." || &**s == "&" {
                        rest = Some(it.next().and_then(V::sym).ok_or_else(|| E::Raise(st("a name must follow `.`"), 0))?.clone());
                        if it.next().is_some() {
                            return err("only one name may follow `.`");
                        }
                    } else {
                        ps.push(s.clone());
                    }
                }
            }
        }
        self.catch_env(env);
        Ok(Closure { name, params: ps, rest, body: body.to_vec(), env: env.clone() })
    }

    fn bind(&mut self, c: &Closure, args: Vec<V>) -> R<Rc<Env>> {
        let n = c.params.len();
        if args.len() < n || (args.len() > n && c.rest.is_none()) {
            return err(format!("{} takes {}{n} argument(s), got {}", c.name.as_deref().unwrap_or("the function"), if c.rest.is_some() { "at least " } else { "" }, args.len()));
        }
        let e = Env::child(&c.env);
        let mut args = args.into_iter();
        let mut vars: Vec<_> = c.params.iter().cloned().zip(args.by_ref()).collect();
        if let Some(r) = &c.rest {
            vars.push((r.clone(), self.list(args.collect())?));
        }
        *e.vars.borrow_mut() = vars;
        Ok(Rc::new(e))
    }

    fn apply(&mut self, f: &V, args: Vec<V>) -> R {
        match self.call(f, args)? {
            Next::Val(v) => Ok(v),
            Next::Go(x, e) => self.eval(&x, &e),
        }
    }

    fn call(&mut self, f: &V, args: Vec<V>) -> R<Next> {
        self.burn(1)?;
        Ok(Next::Val(match f {
            V::Fun(c) => {
                let e = self.bind(c, args)?;
                return self.body(&c.body, &e);
            }
            V::Prim(p) => {
                if args.len() < p.min || args.len() > p.max {
                    return err(format!("{} got {} argument(s), it takes {}", p.name, args.len(), if p.max == p.min { p.min.to_string() } else if p.max == MANY { format!("{} or more", p.min) } else { format!("{} to {}", p.min, p.max) }));
                }
                (p.f)(self, &args)?
            }
            V::Tool(t) => {
                let a = tool_args(&args)?;
                self.host("tool", json!({"name": &**t, "args": a}))?
            }
            V::Key(_) => match args.as_slice() {
                [V::Map(m)] => m.m.get(&K::of(f)?).cloned().unwrap_or(V::Nil),
                [V::Map(m), d] => m.m.get(&K::of(f)?).cloned().unwrap_or_else(|| d.clone()),
                [V::Nil] => V::Nil,
                [V::Nil, d] => d.clone(),
                _ => return err("a keyword looks itself up in a map"),
            },
            V::Map(m) if args.len() == 1 => m.m.get(&K::of(&args[0])?).cloned().unwrap_or(V::Nil),
            _ => return err(format!("{} is not a function: {}", kind(f), show(f, true)?.chars().take(60).collect::<String>())),
        }))
    }

    fn host(&mut self, op: &str, a: Value) -> R {
        let h = self.host.as_ref().ok_or_else(|| E::Raise(st("this program runs without tools"), 0))?;
        let r = h.call(op, a);
        // Time spent waiting counts too.
        if Instant::now() > self.deadline {
            return Err(E::Stop("out of time".into()));
        }
        match r {
            Ok(v) => {
                self.burn(v.as_str().map_or(16, |s| s.len() / 16))?;
                from_json(&v)
            }
            Err(e) => err(e),
        }
    }

    fn expand(&mut self, c: &Closure, args: &[V]) -> R {
        let e = self.bind(c, args.to_vec())?;
        self.block(&c.body, &e)
    }

    fn quasi(&mut self, x: &V, env: &Rc<Env>, level: u32) -> R {
        self.burn(1)?;
        let tag = |n: &str, v: V| list(vec![V::Sym(n.into()), v]);
        match x {
            V::List(l, _) => {
                let it = x.items().unwrap_or(&[]);
                if x.head_is("unquote") && it.len() == 2 {
                    return if level == 1 { self.eval(&it[1], env) } else { tag("unquote", self.quasi(&it[1], env, level - 1)?) };
                }
                if x.head_is("quasiquote") && it.len() == 2 {
                    return tag("quasiquote", self.quasi(&it[1], env, level + 1)?);
                }
                let mut o = vec![];
                for y in it {
                    let yi = y.items().unwrap_or(&[]);
                    if level == 1 && y.head_is("unquote-splicing") && yi.len() == 2 {
                        let v = self.eval(&yi[1], env)?;
                        let v = v.items().ok_or_else(|| E::Raise(st(",@ needs a list"), 0))?;
                        self.burn(v.len() / 16)?;
                        o.extend_from_slice(v);
                    } else {
                        o.push(self.quasi(y, env, level)?);
                    }
                }
                self.burn(o.len() / 16)?;
                mk(o, l.line, l.bracket)
            }
            V::Map(m) => {
                let mut o = BTreeMap::new();
                for (k, v) in &m.m {
                    o.insert(k.clone(), self.quasi(v, env, level)?);
                }
                map(o)
            }
            _ => Ok(x.clone()),
        }
    }

    fn pairs(b: &V) -> R<Vec<(Rc<str>, V)>> {
        let bad = || E::Raise(st("bindings look like ((name value) ...) or [name value ...]"), 0);
        let it = b.items().ok_or_else(bad)?;
        if it.first().is_some_and(|x| x.sym().is_some()) {
            if it.len() % 2 != 0 {
                return Err(bad());
            }
            return it.chunks(2).map(|p| Ok((p[0].sym().ok_or_else(bad)?.clone(), p[1].clone()))).collect();
        }
        it.iter()
            .map(|p| match p.items() {
                Some([n, v]) => Ok((n.sym().ok_or_else(bad)?.clone(), v.clone())),
                Some([n]) => Ok((n.sym().ok_or_else(bad)?.clone(), V::Nil)),
                _ => Err(bad()),
            })
            .collect()
    }

    fn step(&mut self, x: &V, env: &Rc<Env>) -> R<Next> {
        let it = x.items().unwrap_or(&[]);
        if x.bracket() {
            let mut o = Vec::with_capacity(it.len());
            for y in it {
                o.push(self.eval(y, env)?);
            }
            return Ok(Next::Val(self.list(o)?));
        }
        let Some((head, a)) = it.split_first() else { return Ok(Next::Val(V::Nil)) };
        if let V::Sym(s) = head {
            if let Some(r) = self.special(s, a, env)? {
                return Ok(r);
            }
        }
        let f = self.eval(head, env)?;
        if let V::Macro(m) = &f {
            let y = self.expand(m, a)?;
            return Ok(Next::Go(y, env.clone()));
        }
        let mut args = Vec::with_capacity(a.len());
        for y in a {
            args.push(self.eval(y, env)?);
        }
        self.call(&f, args)
    }

    fn special(&mut self, name: &Rc<str>, a: &[V], env: &Rc<Env>) -> R<Option<Next>> {
        let need = |n: usize| if a.len() < n { err(format!("`{name}` needs at least {n} part(s)")) } else { Ok(()) };
        let val = |v: V| Ok(Some(Next::Val(v)));
        let go = |x: &V, e: &Rc<Env>| Ok(Some(Next::Go(x.clone(), e.clone())));
        match &**name {
            "quote" => {
                need(1)?;
                val(a[0].clone())
            }
            "quasiquote" => {
                need(1)?;
                val(self.quasi(&a[0], env, 1)?)
            }
            "unquote" | "unquote-splicing" => err("`,` only works inside a backquote"),
            "if" => {
                need(2)?;
                if self.eval(&a[0], env)?.yes() {
                    go(&a[1], env)
                } else {
                    a.get(2).map_or(val(V::Nil), |x| go(x, env))
                }
            }
            "define" | "def" | "defn" | "defun" => {
                need(2)?;
                let (n, v) = if &**name == "defn" || &**name == "defun" {
                    let n = a[0].sym().ok_or_else(|| E::Raise(st("a function needs a name"), 0))?.clone();
                    (n.clone(), V::Fun(Rc::new(self.closure(Some(n), &a[1], &a[2..], env)?)))
                } else if let V::Sym(n) = &a[0] {
                    if a.len() > 2 {
                        return err("`define` takes one value");
                    }
                    let mut v = self.eval(&a[1], env)?;
                    if let V::Fun(c) = &mut v {
                        if let Some(c) = Rc::get_mut(c).filter(|c| c.name.is_none()) {
                            c.name = Some(n.clone());
                        }
                    }
                    (n.clone(), v)
                } else {
                    let V::List(l, s) = &a[0] else { return err("`define` needs a name") };
                    let n = a[0].items().and_then(|i| i.first()).and_then(V::sym).ok_or_else(|| E::Raise(st("a function needs a name"), 0))?.clone();
                    (n.clone(), V::Fun(Rc::new(self.closure(Some(n), &V::List(l.clone(), s + 1), &a[1..], env)?)))
                };
                env.def(n, v);
                val(V::Nil)
            }
            "defmacro" => {
                need(2)?;
                let (n, c) = match &a[0] {
                    V::Sym(n) => (n.clone(), self.closure(Some(n.clone()), &a[1], &a[2..], env)?),
                    V::List(l, s) if !a[0].items().unwrap_or(&[]).is_empty() => {
                        let n = a[0].items().and_then(|i| i[0].sym()).ok_or_else(|| E::Raise(st("a macro needs a name"), 0))?.clone();
                        (n.clone(), self.closure(Some(n), &V::List(l.clone(), s + 1), &a[1..], env)?)
                    }
                    _ => return err("a macro needs a name"),
                };
                env.def(n, V::Macro(Rc::new(c)));
                val(V::Nil)
            }
            "lambda" | "fn" => {
                need(1)?;
                val(V::Fun(Rc::new(self.closure(None, &a[0], &a[1..], env)?)))
            }
            "set!" => {
                need(2)?;
                let n = a[0].sym().ok_or_else(|| E::Raise(st("`set!` needs a name"), 0))?;
                let v = self.eval(&a[1], env)?;
                if !env.set(n, v.clone()) {
                    return err(format!("`{n}` is not defined, so it cannot be set"));
                }
                val(v)
            }
            "let" | "let*" | "letrec" => {
                need(1)?;
                if let (V::Sym(n), "let") = (&a[0], &**name) {
                    need(2)?;
                    let ps = Self::pairs(&a[1])?;
                    let mut args = vec![];
                    for (_, x) in &ps {
                        args.push(self.eval(x, env)?);
                    }
                    let e = Rc::new(Env::child(env));
                    let params = list(ps.iter().map(|p| V::Sym(p.0.clone())).collect())?;
                    let f = V::Fun(Rc::new(self.closure(Some(n.clone()), &params, &a[2..], &e)?));
                    e.def(n.clone(), f.clone());
                    return self.call(&f, args).map(Some);
                }
                let ps = Self::pairs(&a[0])?;
                let e = Rc::new(Env::child(env));
                match &**name {
                    "let" => {
                        let mut vs = vec![];
                        for (n, x) in ps {
                            vs.push((n, self.eval(&x, env)?));
                        }
                        vs.into_iter().for_each(|(n, v)| e.def(n, v));
                        Ok(Some(self.body(&a[1..], &e)?))
                    }
                    "letrec" => {
                        ps.iter().for_each(|(n, _)| e.def(n.clone(), V::Nil));
                        for (n, x) in ps {
                            let v = self.eval(&x, &e)?;
                            e.def(n, v);
                        }
                        Ok(Some(self.body(&a[1..], &e)?))
                    }
                    // One frame per name: a closure made for an earlier one keeps seeing that one.
                    _ => {
                        let mut e = e;
                        for (n, x) in ps {
                            let v = self.eval(&x, &e)?;
                            e = Rc::new(Env::child(&e));
                            e.def(n, v);
                        }
                        Ok(Some(self.body(&a[1..], &e)?))
                    }
                }
            }
            "begin" | "do" => Ok(Some(self.body(a, env)?)),
            "when" | "unless" => {
                need(1)?;
                if self.eval(&a[0], env)?.yes() == (&**name == "when") {
                    Ok(Some(self.body(&a[1..], env)?))
                } else {
                    val(V::Nil)
                }
            }
            "and" | "or" => {
                let and = &**name == "and";
                let Some((last, first)) = a.split_last() else { return val(if and { V::Bool(true) } else { V::Nil }) };
                for x in first {
                    let v = self.eval(x, env)?;
                    if v.yes() != and {
                        return val(v);
                    }
                }
                go(last, env)
            }
            "while" => {
                need(1)?;
                while self.eval(&a[0], env)?.yes() {
                    self.block(&a[1..], env)?;
                }
                val(V::Nil)
            }
            "cond" => {
                for c in a {
                    let Some((t, b)) = c.items().and_then(|i| i.split_first()) else { return err("a `cond` line looks like (test value)") };
                    if t.is_sym("else") || matches!(t, V::Key(k) if &**k == "else") {
                        return Ok(Some(self.body(b, env)?));
                    }
                    let v = self.eval(t, env)?;
                    if v.yes() {
                        if let [arrow, f] = b {
                            if arrow.is_sym("=>") {
                                let f = self.eval(f, env)?;
                                return self.call(&f, vec![v]).map(Some);
                            }
                        }
                        return if b.is_empty() { val(v) } else { Ok(Some(self.body(b, env)?)) };
                    }
                }
                val(V::Nil)
            }
            "case" => {
                need(1)?;
                let v = self.eval(&a[0], env)?;
                for c in &a[1..] {
                    let Some((t, b)) = c.items().and_then(|i| i.split_first()) else { return err("a `case` line looks like ((value ...) result)") };
                    let hit = if t.is_sym("else") || matches!(t, V::Key(k) if &**k == "else") {
                        true
                    } else if let (V::List(..), Some(xs)) = (t, t.items()) {
                        let mut h = false;
                        for x in xs {
                            h = h || self.same(x, &v)?;
                        }
                        h
                    } else {
                        self.same(t, &v)?
                    };
                    if hit {
                        return Ok(Some(self.body(b, env)?));
                    }
                }
                val(V::Nil)
            }
            "try" => {
                let (mut body, mut catch, mut fin) = (vec![], None, None);
                for x in a {
                    if x.head_is("catch") {
                        catch = Some(x);
                    } else if x.head_is("finally") {
                        fin = Some(x);
                    } else {
                        body.push(x.clone());
                    }
                }
                let mut r = self.block(&body, env);
                if let (Err(E::Raise(v, line)), Some(c)) = (&r, catch) {
                    let c = c.items().unwrap_or(&[]);
                    let n = c.get(1).and_then(V::sym).ok_or_else(|| E::Raise(st("write (catch NAME ...)"), 0))?;
                    let e = Rc::new(Env::child(env));
                    let v = match v {
                        V::Str(m) => map(BTreeMap::from([(K::Key("message".into()), V::Str(m.clone())), (K::Key("line".into()), V::Num(*line as f64))]))?,
                        v => v.clone(),
                    };
                    e.def(n.clone(), v);
                    r = self.block(&c[2..], &e);
                }
                if let (Some(f), false) = (fin, matches!(r, Err(E::Stop(_)))) {
                    self.block(&f.items().unwrap_or(&[])[1..], env)?;
                }
                val(r?)
            }
            "->" | "->>" => {
                need(1)?;
                let mut x = a[0].clone();
                for f in &a[1..] {
                    x = match f {
                        V::List(l, _) => {
                            let mut v = f.items().unwrap_or(&[]).to_vec();
                            let at = if &**name == "->" { 1.min(v.len()) } else { v.len() };
                            v.insert(at, x);
                            mk(v, l.line, false)?
                        }
                        f => list(vec![f.clone(), x])?,
                    };
                }
                go(&x, env)
            }
            "assert" => {
                need(1)?;
                if self.eval(&a[0], env)?.yes() {
                    return val(V::Bool(true));
                }
                let m = match a.get(1) {
                    Some(m) => {
                        let m = self.eval(m, env)?;
                        show(&m, false)?
                    }
                    None => format!("assertion failed: {}", show(&a[0], true)?),
                };
                err(m)
            }
            "macroexpand" => {
                need(1)?;
                let mut x = self.eval(&a[0], env)?;
                while let Some(V::Macro(m)) = x.items().and_then(|i| i.first()).and_then(V::sym).and_then(|s| env.get(s)) {
                    self.burn(1)?;
                    x = self.expand(&m, &x.items().unwrap_or(&[])[1..])?;
                }
                val(x)
            }
            "eval" => {
                need(1)?;
                let x = self.eval(&a[0], env)?;
                go(&x, &env.top_of())
            }
            "load" => {
                need(1)?;
                let top = env.top_of();
                if top.pure {
                    return err("`load` is not available here");
                }
                let n = self.eval(&a[0], env)?;
                let V::Str(n) = n else { return err("`load` needs a name in quotes") };
                // `make-dsl` and `dsl-run` are built in, so Jade's library of that name has nothing to add.
                if &*n == "dsl" {
                    return val(V::Nil);
                }
                let V::Str(t) = self.host("load", json!({ "name": &*n }))? else { return err(format!("no library `{n}`")) };
                let forms = read_all(&t)?;
                val(self.block(&forms, &top)?)
            }
            _ => Ok(None),
        }
    }

    fn same(&mut self, a: &V, b: &V) -> R<bool> {
        self.burn(1)?;
        Ok(match (a, b) {
            (V::Nil, V::Nil) => true,
            (V::Bool(a), V::Bool(b)) => a == b,
            (V::Num(a), V::Num(b)) => a == b,
            (V::Str(a), V::Str(b)) | (V::Sym(a), V::Sym(b)) | (V::Key(a), V::Key(b)) | (V::Tool(a), V::Tool(b)) => a == b,
            (V::List(..), V::List(..)) => {
                let (a, b) = (a.items().unwrap_or(&[]), b.items().unwrap_or(&[]));
                if a.len() != b.len() {
                    return Ok(false);
                }
                for (x, y) in a.iter().zip(b) {
                    if !self.same(x, y)? {
                        return Ok(false);
                    }
                }
                true
            }
            (V::Map(a), V::Map(b)) => {
                if a.m.len() != b.m.len() {
                    return Ok(false);
                }
                for ((k, x), (l, y)) in a.m.iter().zip(&b.m) {
                    if k != l || !self.same(x, y)? {
                        return Ok(false);
                    }
                }
                true
            }
            (V::Fun(a), V::Fun(b)) => Rc::ptr_eq(a, b),
            (V::Prim(a), V::Prim(b)) => std::ptr::eq(*a, *b),
            _ => false,
        })
    }

    fn sort(&mut self, mut v: Vec<V>, less: &V) -> R<Vec<V>> {
        if v.len() < 2 {
            return Ok(v);
        }
        let right = v.split_off(v.len() / 2);
        let (l, r) = (self.sort(v, less)?, self.sort(right, less)?);
        let mut o = Vec::with_capacity(l.len() + r.len());
        let (mut l, mut r) = (l.into_iter().peekable(), r.into_iter().peekable());
        while let (Some(a), Some(b)) = (l.peek(), r.peek()) {
            let args = vec![b.clone(), a.clone()];
            // The right one goes first only when it is really less: equal ones keep their order.
            let take_right = self.apply(less, args)?.yes();
            o.extend(if take_right { r.next() } else { l.next() });
        }
        o.extend(l);
        o.extend(r);
        Ok(o)
    }

    /// Run a program in a sandbox: its own top frame with `verbs`, pure builtins, its own fuel.
    fn dsl(&mut self, verbs: &V, program: &str, fuel: u64) -> R {
        let V::Map(verbs) = verbs else { return err("the first argument must come from make-dsl") };
        let forms = read_all(program)?;
        let top = Env::root(true);
        for (k, v) in &verbs.m {
            top.def(show(&k.v(), false)?.trim_start_matches(':').into(), v.clone());
        }
        self.catch_env(&top);
        let whole = self.fuel;
        let given = fuel.min(whole);
        self.fuel = given;
        let r = self.block(&forms, &top);
        let used = given - self.fuel;
        self.fuel = whole - used;
        match r {
            // Its own limit, not ours: the caller may handle that.
            Err(E::Stop(m)) if self.fuel > 0 && m.starts_with("out of fuel") => err("the program used up its steps"),
            r => r,
        }
    }
}

impl Drop for Lisp {
    fn drop(&mut self) {
        for w in std::mem::take(&mut self.caught) {
            if let Some(e) = w.upgrade() {
                let vars = std::mem::take(&mut *e.vars.borrow_mut());
                let top = std::mem::take(&mut *e.top.borrow_mut());
                drop((vars, top));
            }
        }
    }
}

/// `:key value ...` or one map -> a JSON object.
fn tool_args(a: &[V]) -> R<Value> {
    let mut left = 200_000;
    match a {
        [] => Ok(json!({})),
        [m @ V::Map(_)] => to_json(m, &mut left),
        _ if a.len() % 2 == 0 => {
            let mut o = serde_json::Map::new();
            for p in a.chunks(2) {
                let V::Key(k) = &p[0] else { return err("tool arguments look like :name value") };
                o.insert(k.to_string(), to_json(&p[1], &mut left)?);
            }
            Ok(Value::Object(o))
        }
        _ => err("tool arguments look like :name value, or one map"),
    }
}

// ── builtins ────────────────────────────────────────────────────────────────

const MANY: usize = usize::MAX;

struct Prim {
    name: &'static str,
    min: usize,
    max: usize,
    /// Reaches outside the program: not in a sandbox.
    host: bool,
    f: fn(&mut Lisp, &[V]) -> R,
}

fn prim(n: &str) -> Option<&'static Prim> {
    static MAP: std::sync::OnceLock<HashMap<&'static str, &'static Prim>> = std::sync::OnceLock::new();
    MAP.get_or_init(|| PRIMS.iter().map(|p| (p.name, p)).collect()).get(n).copied()
}

fn n(v: &V) -> R<f64> {
    match v {
        V::Num(n) => Ok(*n),
        v => err(format!("a number was expected, not {}", kind(v))),
    }
}
fn idx(v: &V) -> R<usize> {
    let x = n(v)?;
    if x < 0.0 || x.fract() != 0.0 || x > 1e9 {
        return err("a whole number from 0 up was expected");
    }
    Ok(x as usize)
}
fn s(v: &V) -> R<&Rc<str>> {
    match v {
        V::Str(s) => Ok(s),
        v => err(format!("a string was expected, not {}", kind(v))),
    }
}
/// The name of a string, keyword or symbol.
fn nm(v: &V) -> R<&Rc<str>> {
    match v {
        V::Str(s) | V::Key(s) | V::Sym(s) => Ok(s),
        v => err(format!("a name was expected, not {}", kind(v))),
    }
}
fn l(v: &V) -> R<&[V]> {
    v.items().ok_or_else(|| E::Raise(st(format!("a list was expected, not {}", kind(v))), 0))
}
fn mp(v: &V) -> R<BTreeMap<K, V>> {
    match v {
        V::Map(m) => Ok(m.m.clone()),
        V::Nil => Ok(BTreeMap::new()),
        v => err(format!("a map was expected, not {}", kind(v))),
    }
}
fn finite(x: f64) -> R {
    if x.is_finite() {
        Ok(V::Num(x))
    } else {
        err("the result is not a number")
    }
}
/// Items of a list, or the [key value] pairs of a map.
fn seq(i: &mut Lisp, v: &V) -> R<Vec<V>> {
    let o = match v {
        V::Map(m) => m.m.iter().map(|(k, x)| list(vec![k.v(), x.clone()])).collect::<R<Vec<_>>>()?,
        V::Str(s) => s.chars().map(|c| st(c.to_string())).collect(),
        v => l(v)?.to_vec(),
    };
    i.burn(o.len() / 16)?;
    Ok(o)
}
fn order(a: &V, b: &V) -> R<Ordering> {
    Ok(match (a, b) {
        (V::Num(a), V::Num(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
        (V::Str(a), V::Str(b)) | (V::Key(a), V::Key(b)) | (V::Sym(a), V::Sym(b)) => a.cmp(b),
        _ => return err(format!("{} and {} have no order", kind(a), kind(b))),
    })
}
fn chain(a: &[V], ok: fn(Ordering) -> bool) -> R {
    for w in a.windows(2) {
        if !ok(order(&w[0], &w[1])?) {
            return Ok(V::Bool(false));
        }
    }
    Ok(V::Bool(true))
}
fn re(i: &mut Lisp, v: &V) -> R<regex::Regex> {
    i.burn(500)?;
    regex::RegexBuilder::new(s(v)?).size_limit(1 << 20).build().map_err(|e| E::Raise(st(format!("bad pattern: {e}")), 0))
}
fn jv(v: &V) -> R<Value> {
    to_json(v, &mut 200_000)
}
fn path_get(m: &V, k: &V) -> R {
    Ok(match (m, k) {
        (V::Map(m), k) => m.m.get(&K::of(k)?).cloned().unwrap_or(V::Nil),
        (V::List(..), V::Num(_)) => l(m)?.get(idx(k)?).cloned().unwrap_or(V::Nil),
        _ => V::Nil,
    })
}

macro_rules! prims {
    ($($name:literal $min:tt $max:tt $host:tt |$i:pat_param, $a:ident| $body:expr;)*) => {
        static PRIMS: &[Prim] = &[$(Prim { name: $name, min: $min, max: $max, host: $host, f: { fn f($i: &mut Lisp, $a: &[V]) -> R { $body } f } }),*];
    };
}

prims! {
    // numbers
    "+" 0 MANY false |_, a| finite(a.iter().map(n).sum::<R<f64>>()?);
    "*" 0 MANY false |_, a| finite(a.iter().map(n).product::<R<f64>>()?);
    "-" 1 MANY false |_, a| {
        let x = n(&a[0])?;
        if a.len() == 1 { return Ok(V::Num(-x)); }
        finite(x - a[1..].iter().map(n).sum::<R<f64>>()?)
    };
    "/" 1 MANY false |_, a| {
        let (mut x, r) = if a.len() == 1 { (1.0, a) } else { (n(&a[0])?, &a[1..]) };
        for y in r {
            let y = n(y)?;
            if y == 0.0 { return err("division by zero"); }
            x /= y;
        }
        finite(x)
    };
    "quotient" 2 2 false |_, a| { if n(&a[1])? == 0.0 { return err("division by zero"); } finite((n(&a[0])? / n(&a[1])?).trunc()) };
    "remainder" 2 2 false |_, a| { if n(&a[1])? == 0.0 { return err("division by zero"); } finite(n(&a[0])? % n(&a[1])?) };
    "mod" 2 2 false |_, a| { let (x, y) = (n(&a[0])?, n(&a[1])?); if y == 0.0 { return err("division by zero"); } finite(x - y * (x / y).floor()) };
    "abs" 1 1 false |_, a| finite(n(&a[0])?.abs());
    "min" 1 MANY false |_, a| { let mut m = n(&a[0])?; for x in a { m = m.min(n(x)?); } Ok(V::Num(m)) };
    "max" 1 MANY false |_, a| { let mut m = n(&a[0])?; for x in a { m = m.max(n(x)?); } Ok(V::Num(m)) };
    "floor" 1 1 false |_, a| finite(n(&a[0])?.floor());
    "ceil" 1 1 false |_, a| finite(n(&a[0])?.ceil());
    "round" 1 2 false |_, a| { let p = 10f64.powi(a.get(1).map(idx).transpose()?.unwrap_or(0).min(15) as i32); finite((n(&a[0])? * p).round() / p) };
    "sqrt" 1 1 false |_, a| finite(n(&a[0])?.sqrt());
    "expt" 2 2 false |_, a| finite(n(&a[0])?.powf(n(&a[1])?));
    "exp" 1 1 false |_, a| finite(n(&a[0])?.exp());
    "log" 1 1 false |_, a| finite(n(&a[0])?.ln());
    "sin" 1 1 false |_, a| finite(n(&a[0])?.sin());
    "cos" 1 1 false |_, a| finite(n(&a[0])?.cos());
    "atan" 1 2 false |_, a| finite(match a.get(1) { Some(x) => n(&a[0])?.atan2(n(x)?), None => n(&a[0])?.atan() });
    // comparing
    "=" 1 MANY false |i, a| { for w in a.windows(2) { if !i.same(&w[0], &w[1])? { return Ok(V::Bool(false)); } } Ok(V::Bool(true)) };
    "equal?" 2 2 false |i, a| Ok(V::Bool(i.same(&a[0], &a[1])?));
    "eq?" 2 2 false |i, a| Ok(V::Bool(i.same(&a[0], &a[1])?));
    "not=" 2 2 false |i, a| Ok(V::Bool(!i.same(&a[0], &a[1])?));
    "<" 1 MANY false |_, a| chain(a, |o| o == Ordering::Less);
    ">" 1 MANY false |_, a| chain(a, |o| o == Ordering::Greater);
    "<=" 1 MANY false |_, a| chain(a, |o| o != Ordering::Greater);
    ">=" 1 MANY false |_, a| chain(a, |o| o != Ordering::Less);
    "not" 1 1 false |_, a| Ok(V::Bool(!a[0].yes()));
    // what is it
    "nil?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Nil)));
    "null?" 1 1 false |_, a| Ok(V::Bool(a[0].items().is_some_and(|x| x.is_empty())));
    "list?" 1 1 false |_, a| Ok(V::Bool(a[0].items().is_some()));
    "pair?" 1 1 false |_, a| Ok(V::Bool(a[0].items().is_some_and(|x| !x.is_empty())));
    "map?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Map(_))));
    "string?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Str(_))));
    "number?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Num(_))));
    "symbol?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Sym(_))));
    "keyword?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Key(_))));
    "boolean?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Bool(_))));
    "procedure?" 1 1 false |_, a| Ok(V::Bool(matches!(a[0], V::Fun(_) | V::Prim(_) | V::Tool(_))));
    "zero?" 1 1 false |_, a| Ok(V::Bool(n(&a[0])? == 0.0));
    "even?" 1 1 false |_, a| Ok(V::Bool(n(&a[0])? % 2.0 == 0.0));
    "odd?" 1 1 false |_, a| Ok(V::Bool(n(&a[0])? % 2.0 != 0.0));
    "empty?" 1 1 false |_, a| Ok(V::Bool(match &a[0] { V::Str(s) => s.is_empty(), V::Map(m) => m.m.is_empty(), v => l(v)?.is_empty() }));
    // lists
    "list" 0 MANY false |i, a| i.list(a.to_vec());
    "cons" 2 2 false |i, a| { let r = l(&a[1])?; let mut v = Vec::with_capacity(r.len() + 1); v.push(a[0].clone()); v.extend_from_slice(r); i.list(v) };
    "car" 1 1 false |_, a| Ok(l(&a[0])?.first().cloned().unwrap_or(V::Nil));
    "first" 1 1 false |_, a| Ok(l(&a[0])?.first().cloned().unwrap_or(V::Nil));
    "second" 1 1 false |_, a| Ok(l(&a[0])?.get(1).cloned().unwrap_or(V::Nil));
    "last" 1 1 false |_, a| Ok(l(&a[0])?.last().cloned().unwrap_or(V::Nil));
    "cdr" 1 1 false |_, a| tail(&a[0], 1);
    "rest" 1 1 false |_, a| tail(&a[0], 1);
    "drop" 2 2 false |_, a| tail(&a[1], idx(&a[0])?);
    "take" 2 2 false |i, a| { let v = l(&a[1])?; i.list(v[..idx(&a[0])?.min(v.len())].to_vec()) };
    "nth" 2 3 false |_, a| {
        let (v, k) = if matches!(a[0], V::Num(_)) { (&a[1], &a[0]) } else { (&a[0], &a[1]) };
        match (l(v)?.get(idx(k)?), a.get(2)) { (Some(x), _) => Ok(x.clone()), (None, Some(d)) => Ok(d.clone()), _ => err(format!("the list has no item {}", show(k, true)?)) }
    };
    "length" 1 1 false |_, a| count(&a[0]);
    "count" 1 1 false |_, a| count(&a[0]);
    "append" 0 MANY false |i, a| { let mut v = vec![]; for x in a { let x = l(x)?; i.burn(x.len() / 16)?; v.extend_from_slice(x); } list(v) };
    "reverse" 1 1 false |i, a| i.list(l(&a[0])?.iter().rev().cloned().collect());
    "range" 1 3 false |i, a| {
        let (from, to) = if a.len() == 1 { (0.0, n(&a[0])?) } else { (n(&a[0])?, n(&a[1])?) };
        let by = a.get(2).map(n).transpose()?.unwrap_or(1.0);
        if by == 0.0 { return err("the step cannot be 0"); }
        let c = ((to - from) / by).ceil().max(0.0);
        if c > 1e6 { return err("the range is longer than a million"); }
        i.burn(c as usize)?;
        list((0..c as usize).map(|k| V::Num(from + by * k as f64)).collect())
    };
    "map" 2 MANY false |i, a| {
        let ls = a[1..].iter().map(|x| seq(i, x)).collect::<R<Vec<_>>>()?;
        let len = ls.iter().map(Vec::len).min().unwrap_or(0);
        let mut o = vec![];
        for k in 0..len { o.push(i.apply(&a[0], ls.iter().map(|l| l[k].clone()).collect())?); }
        i.list(o)
    };
    "for-each" 2 2 false |i, a| { for x in seq(i, &a[1])? { i.apply(&a[0], vec![x])?; } Ok(V::Nil) };
    "filter" 2 2 false |i, a| { let mut o = vec![]; for x in seq(i, &a[1])? { if i.apply(&a[0], vec![x.clone()])?.yes() { o.push(x); } } i.list(o) };
    "remove" 2 2 false |i, a| { let mut o = vec![]; for x in seq(i, &a[1])? { if !i.apply(&a[0], vec![x.clone()])?.yes() { o.push(x); } } i.list(o) };
    "reduce" 2 3 false |i, a| {
        let mut it = seq(i, a.last().unwrap())?.into_iter();
        let mut acc = if a.len() == 3 { a[1].clone() } else { match it.next() { Some(x) => x, None => return i.apply(&a[0], vec![]) } };
        for x in it { acc = i.apply(&a[0], vec![acc, x])?; }
        Ok(acc)
    };
    "find" 2 2 false |i, a| { for x in seq(i, &a[1])? { if i.apply(&a[0], vec![x.clone()])?.yes() { return Ok(x); } } Ok(V::Nil) };
    "some" 2 2 false |i, a| { for x in seq(i, &a[1])? { let v = i.apply(&a[0], vec![x])?; if v.yes() { return Ok(v); } } Ok(V::Nil) };
    "every?" 2 2 false |i, a| { for x in seq(i, &a[1])? { if !i.apply(&a[0], vec![x])?.yes() { return Ok(V::Bool(false)); } } Ok(V::Bool(true)) };
    "member" 2 2 false |i, a| { for (k, x) in l(&a[1])?.iter().enumerate() { if i.same(&a[0], x)? { return tail(&a[1], k); } } Ok(V::Bool(false)) };
    "assoc-list" 2 2 false |i, a| { for x in l(&a[1])? { if let Some(k) = l(x)?.first() { if i.same(&a[0], k)? { return Ok(x.clone()); } } } Ok(V::Bool(false)) };
    "apply" 2 MANY false |i, a| { let (last, m) = a[1..].split_last().unwrap(); let mut v = m.to_vec(); let x = l(last)?; i.burn(x.len() / 16)?; v.extend_from_slice(x); i.apply(&a[0], v) };
    "sort" 1 2 false |i, a| { let (v, f) = match a { [f @ (V::Fun(_) | V::Prim(_)), v] | [v, f] => (v, f.clone()), _ => (&a[0], V::Prim(prim("<").unwrap())) }; let v = seq(i, v)?; let v = i.sort(v, &f)?; i.list(v) };
    "sort-by" 2 2 false |i, a| {
        let mut v = vec![];
        for x in seq(i, &a[1])? { v.push((i.apply(&a[0], vec![x.clone()])?, x)); }
        i.burn(v.len() * 4)?;
        for w in v.windows(2) { order(&w[0].0, &w[1].0)?; }
        v.sort_by(|p, q| order(&p.0, &q.0).unwrap_or(Ordering::Equal));
        i.list(v.into_iter().map(|p| p.1).collect())
    };
    "distinct" 1 1 false |i, a| {
        let mut o: Vec<V> = vec![];
        'x: for x in seq(i, &a[0])? { for y in &o { if i.same(&x, y)? { continue 'x; } } o.push(x); }
        i.list(o)
    };
    "group-by" 2 2 false |i, a| {
        let mut g: BTreeMap<K, Vec<V>> = BTreeMap::new();
        for x in seq(i, &a[1])? { let k = i.apply(&a[0], vec![x.clone()])?; g.entry(K::of(&k)?).or_default().push(x); }
        map(g.into_iter().map(|(k, v)| Ok((k, list(v)?))).collect::<R<_>>()?)
    };
    // maps (a change makes a new map)
    "hash-map" 0 MANY false |i, a| { if a.len() % 2 != 0 { return err("a map needs a value for every key"); } i.burn(a.len() / 8)?; map(a.chunks(2).map(|p| Ok((K::of(&p[0])?, p[1].clone()))).collect::<R<_>>()?) };
    "get" 2 3 false |_, a| Ok(match path_get(&a[0], &a[1])? { V::Nil => a.get(2).cloned().unwrap_or(V::Nil), v => v });
    "get-in" 2 3 false |_, a| { let mut v = a[0].clone(); for k in l(&a[1])? { v = path_get(&v, k)?; } Ok(match v { V::Nil => a.get(2).cloned().unwrap_or(V::Nil), v => v }) };
    "assoc" 3 MANY false |i, a| { if a.len() % 2 != 1 { return err("assoc takes a map, then keys with values"); } let mut m = mp(&a[0])?; i.burn(m.len() / 8 + a.len())?; for p in a[1..].chunks(2) { m.insert(K::of(&p[0])?, p[1].clone()); } map(m) };
    "dissoc" 1 MANY false |i, a| { let mut m = mp(&a[0])?; i.burn(m.len() / 8 + a.len())?; for k in &a[1..] { m.remove(&K::of(k)?); } map(m) };
    "update" 3 MANY false |i, a| {
        let mut m = mp(&a[0])?;
        i.burn(m.len() / 8)?;
        let k = K::of(&a[1])?;
        let mut v = vec![m.get(&k).cloned().unwrap_or(V::Nil)];
        v.extend_from_slice(&a[3..]);
        let x = i.apply(&a[2], v)?;
        m.insert(k, x);
        map(m)
    };
    "merge" 0 MANY false |i, a| { let mut o = BTreeMap::new(); for m in a { let m = mp(m)?; i.burn(m.len() / 8)?; o.extend(m); } map(o) };
    "keys" 1 1 false |i, a| i.list(mp(&a[0])?.keys().map(K::v).collect());
    "vals" 1 1 false |i, a| i.list(mp(&a[0])?.into_values().collect());
    "contains?" 2 2 false |i, a| Ok(V::Bool(match &a[0] { V::Str(x) => x.contains(&**s(&a[1])?), V::Map(m) => m.m.contains_key(&K::of(&a[1])?), v => { for x in l(v)? { if i.same(x, &a[1])? { return Ok(V::Bool(true)); } } false } }));
    // text
    "str" 0 MANY false |i, a| { let mut o = String::new(); for x in a { if !matches!(x, V::Nil) { put(x, false, &mut o)?; } } i.text(o) };
    "string-append" 0 MANY false |i, a| { let mut o = String::new(); for x in a { o.push_str(s(x)?); if o.len() > MAX_STR { break; } } i.text(o) };
    "repr" 1 1 false |i, a| { let t = show(&a[0], true)?; i.text(t) };
    "format" 1 MANY false |i, a| {
        // ~a plain, ~s as written in code, ~d a number, ~% new line, ~~ a tilde
        let (f, mut rest, mut o) = (s(&a[0])?.clone(), a[1..].iter(), String::new());
        let mut c = f.chars();
        while let Some(x) = c.next() {
            if x != '~' { o.push(x); continue; }
            match c.next() {
                Some('%') => o.push('\n'),
                Some('~') => o.push('~'),
                Some(k @ ('a' | 's' | 'd')) => put(rest.next().ok_or_else(|| E::Raise(st("format: too few values"), 0))?, k == 's', &mut o)?,
                _ => return err("format knows ~a ~s ~d ~% ~~"),
            }
        }
        i.text(o)
    };
    "string-length" 1 1 false |_, a| Ok(V::Num(s(&a[0])?.chars().count() as f64));
    "substring" 2 3 false |i, a| {
        let t = s(&a[0])?;
        let from = idx(&a[1])?;
        let to = a.get(2).map(idx).transpose()?.unwrap_or(usize::MAX);
        let o = t.chars().skip(from).take(to.saturating_sub(from)).collect();
        i.burn(t.len() / 16)?;
        i.text(o)
    };
    "string-split" 1 2 false |i, a| {
        let t = s(&a[0])?.clone();
        i.burn(t.len() / 16)?;
        let v = match a.get(1) { Some(d) => { let d = s(d)?; if d.is_empty() { return seq(i, &a[0]).and_then(list); } t.split(&**d).map(st).collect() } None => t.split_whitespace().map(st).collect() };
        i.list(v)
    };
    "string-join" 1 2 false |i, a| { let d = a.get(1).map(s).transpose()?.cloned().unwrap_or_else(|| "".into()); let mut o = String::new(); for (k, x) in l(&a[0])?.iter().enumerate() { if k > 0 { o.push_str(&d); } put(x, false, &mut o)?; } i.text(o) };
    "string-trim" 1 1 false |i, a| { let t = s(&a[0])?.trim().to_string(); i.text(t) };
    "string-upcase" 1 1 false |i, a| { let t = s(&a[0])?.to_uppercase(); i.text(t) };
    "string-downcase" 1 1 false |i, a| { let t = s(&a[0])?.to_lowercase(); i.text(t) };
    "string-replace" 3 3 false |i, a| {
        let (t, x, y) = (s(&a[0])?, s(&a[1])?, s(&a[2])?);
        if x.is_empty() { return err("nothing to look for"); }
        i.burn(t.len() / 8)?;
        if t.len() + t.matches(&**x).count() * y.len() > MAX_STR { return err("the text is longer than 1 MB"); }
        let o = t.replace(&**x, y);
        i.text(o)
    };
    "string-contains?" 2 2 false |i, a| { i.burn(s(&a[0])?.len() / 16)?; Ok(V::Bool(s(&a[0])?.contains(&**s(&a[1])?))) };
    "starts-with?" 2 2 false |_, a| Ok(V::Bool(s(&a[0])?.starts_with(&**s(&a[1])?)));
    "ends-with?" 2 2 false |_, a| Ok(V::Bool(s(&a[0])?.ends_with(&**s(&a[1])?)));
    "string->number" 1 1 false |_, a| Ok(s(&a[0])?.trim().parse::<f64>().ok().filter(|x| x.is_finite()).map_or(V::Nil, V::Num));
    "number->string" 1 1 false |_, a| Ok(st(n(&a[0])?.to_string()));
    "symbol" 1 1 false |_, a| Ok(V::Sym(nm(&a[0])?.clone()));
    "keyword" 1 1 false |_, a| Ok(V::Key(nm(&a[0])?.clone()));
    "name" 1 1 false |_, a| Ok(V::Str(nm(&a[0])?.clone()));
    // (regex-match PATTERN TEXT) -> (whole group1 ...) or nil
    "regex-match" 2 2 false |i, a| {
        let r = re(i, &a[0])?;
        let t = s(&a[1])?;
        i.burn(t.len() / 4)?;
        match r.captures(t) { Some(c) => i.list(c.iter().map(|g| g.map_or(V::Nil, |g| st(g.as_str()))).collect()), None => Ok(V::Nil) }
    };
    "regex-find-all" 2 2 false |i, a| { let r = re(i, &a[0])?; let t = s(&a[1])?; i.burn(t.len() / 4)?; i.list(r.find_iter(t).map(|m| st(m.as_str())).collect()) };
    "json-parse" 1 1 false |i, a| { let t = s(&a[0])?; i.burn(t.len() / 4)?; from_json(&serde_json::from_str(t).map_err(|e| E::Raise(st(format!("not JSON: {e}")), 0))?) };
    "json-string" 1 1 false |i, a| { let t = jv(&a[0])?.to_string(); i.text(t) };
    // the language itself
    "print" 0 MANY false |i, a| {
        let mut o = String::new();
        for (k, x) in a.iter().enumerate() { if k > 0 { o.push(' '); } put(x, false, &mut o)?; }
        o.push('\n');
        i.burn(o.len() / 16)?;
        if i.out.len() + o.len() <= MAX_OUT { i.out.push_str(&o); } else { i.cut = true; }
        Ok(V::Nil)
    };
    "error" 1 MANY false |_, a| { let mut o = String::new(); for (k, x) in a.iter().enumerate() { if k > 0 { o.push(' '); } put(x, false, &mut o)?; } err(o) };
    "raise" 1 1 false |_, a| Err(E::Raise(a[0].clone(), 0));
    "error-message" 1 1 false |_, a| Ok(st(match &a[0] { V::Map(m) => match m.m.get(&K::Key("message".into())) { Some(x) => show(x, false)?, None => show(&a[0], true)? }, v => show(v, false)? }));
    "gensym" 0 1 false |i, _a| { i.gensym += 1; Ok(V::Sym(format!("#:g{}", i.gensym).into())) };
    "read-all" 1 1 false |i, a| { let t = s(&a[0])?; i.burn(t.len() / 4)?; let v = read_all(t)?; i.list(v) };
    "identity" 1 1 false |_, a| Ok(a[0].clone());
    "builtins" 0 0 false |i, _a| i.list(PRIMS.iter().map(|p| st(p.name)).collect());
    // (make-dsl {:verb function ...} :pure): every sandbox is pure; the word is accepted for Jade's programs
    "make-dsl" 1 2 false |_, a| { let m = mp(&a[0])?; if a.get(1).is_some_and(|k| !matches!(k, V::Key(k) if &**k == "pure")) { return err("make-dsl knows only :pure"); } map(m) };
    "dsl-run" 2 3 false |i, a| { let f = a.get(2).map(idx).transpose()?.unwrap_or(100_000) as u64; let t = s(&a[1])?.clone(); i.dsl(&a[0], &t, f) };
    // outside
    "now" 0 0 true |_, _a| Ok(V::Num(chrono::Utc::now().timestamp() as f64));
    "today" 0 0 true |_, _a| Ok(st(chrono::Local::now().format("%Y-%m-%d").to_string()));
    "jade/tool" 1 2 true |i, a| { let t = tool_args(&a[1..])?; i.host("tool", json!({"name": &**s(&a[0])?, "args": t})) };
    "jade/ask" 1 2 true |i, a| i.host("ask", json!({"prompt": &**s(&a[0])?, "system": a.get(1).map(jv).transpose()?}));
    "jade/decide" 1 1 true |i, a| i.host("decide", jv(&a[0])?);
    "jade/search" 1 2 true |i, a| i.host("search", json!({"query": &**s(&a[0])?, "limit": a.get(1).map(idx).transpose()?}));
    "jade/kv-get" 1 1 true |i, a| i.host("kv-get", json!({"key": &**nm(&a[0])?}));
    "jade/kv-set" 2 2 true |i, a| i.host("kv-set", json!({"key": &**nm(&a[0])?, "value": jv(&a[1])?}));
    "read-file" 1 1 true |i, a| i.host("read", json!({"path": &**s(&a[0])?}));
    "file-exists?" 1 1 true |i, a| Ok(V::Bool(!matches!(i.host("read", json!({"path": &**s(&a[0])?}))?, V::Nil)));
    "write-file" 2 2 true |i, a| i.host("write", json!({"path": &**s(&a[0])?, "content": &**s(&a[1])?}));
    "list-dir" 0 1 true |i, a| i.host("list", json!({"prefix": a.first().map(s).transpose()?.map(|x| x.to_string())}));
}

fn tail(v: &V, by: usize) -> R {
    let len = l(v)?.len();
    Ok(match v {
        V::List(r, s) => V::List(r.clone(), s + by.min(len) as u32),
        _ => V::Nil,
    })
}
fn count(v: &V) -> R {
    Ok(V::Num(match v {
        V::Str(s) => s.chars().count(),
        V::Map(m) => m.m.len(),
        v => l(v)?.len(),
    } as f64))
}

// ── running a program ───────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
pub struct LispReport {
    pub ok: bool,
    pub output: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub fuel_used: u64,
    pub millis: u128,
}

impl LispReport {
    fn failed(e: String) -> Self {
        LispReport { ok: false, output: String::new(), result: None, error: Some(e), fuel_used: 0, millis: 0 }
    }
    pub fn text(&self) -> String {
        let mut o = String::new();
        if !self.output.is_empty() {
            o.push_str(&format!("output:\n{}", self.output));
        }
        if let Some(r) = &self.result {
            o.push_str(&format!("=> {r}\n"));
        }
        if let Some(e) = &self.error {
            o.push_str(&format!("ERROR: {e}\n"));
        }
        o.push_str(&format!("[{} steps, {} ms]", self.fuel_used, self.millis));
        o
    }
}

fn run_here(code: &str, args: &Value, pure: bool, fuel: u64, host: Option<Box<dyn Host>>) -> LispReport {
    let started = Instant::now();
    let mut i = Lisp::new(fuel, host);
    let top = Env::root(pure);
    i.catch_env(&top);
    let r = (|| {
        let a = from_json(args)?;
        top.def("args".into(), a);
        let forms = read_all(code)?;
        let v = i.block(&forms, &top)?;
        show(&v, true)
    })();
    let (result, error) = match r {
        Ok(v) => (Some(v), None),
        Err(E::Stop(m)) => (None, Some(m)),
        Err(E::Raise(v, line)) => {
            let m = match &v {
                V::Str(m) => m.to_string(),
                v => show(v, true).unwrap_or_else(|_| "an error value too long to show".into()),
            };
            (None, Some(if line > 0 { format!("line {line}: {m}") } else { m }))
        }
    };
    let mut output = std::mem::take(&mut i.out);
    if i.cut {
        output.push_str("[more output was left out]\n");
    }
    LispReport { ok: error.is_none(), output, result, error, fuel_used: fuel - i.fuel, millis: started.elapsed().as_millis() }
}

struct Vault {
    agent: Arc<Agent>,
    cfg: ScriptConfig,
    h: tokio::runtime::Handle,
    until: Instant,
    calls: Cell<u32>,
}

impl Vault {
    async fn go(&self, op: &str, a: Value) -> Result<Value, String> {
        let ctx = &self.agent.ctx;
        let s = |k: &str| a[k].as_str().ok_or_else(|| format!("missing `{k}`"));
        let need = |on: bool, what: &str| if on { Ok(()) } else { Err(format!("this is off: the owner must set scripts.{what} in agent.json")) };
        match op {
            "tool" => {
                let name = s("name")?;
                if ["lisp", "script", "delegate"].contains(&name) {
                    return Err(format!("a program cannot call `{name}`"));
                }
                let t = self.agent.tools.allowed(name, true, false).ok_or_else(|| format!("no tool `{name}` is available"))?;
                if ["write", "edit", "template", "memory"].contains(&name) {
                    need(self.cfg.write || self.cfg.tools, "write")?;
                } else if !t.read_only() {
                    need(self.cfg.tools, "tools")?;
                }
                t.call(&a["args"], ctx).await.map(Value::String)
            }
            "write" => {
                need(self.cfg.write, "write")?;
                // Through the tool, so that a queue task's permissions apply to it.
                let t = self.agent.tools.allowed("write", true, false).ok_or("no `write` tool")?;
                t.call(&json!({"path": s("path")?, "content": s("content")?}), ctx).await.map(Value::String)
            }
            "read" => Ok(note_by_path(&ctx.vault, s("path")?).await?.map_or(Value::Null, |n| json!(n.content))),
            "load" => {
                let n = s("name")?;
                for p in [format!("Jade/Lisp/lib/{n}.jl"), format!("Jade/Lisp/lib/{n}"), n.to_string()] {
                    if let Some(n) = note_by_path(&ctx.vault, &p).await? {
                        return Ok(json!(code_of(&n.content)));
                    }
                }
                Ok(Value::Null)
            }
            "list" => {
                let p = a["prefix"].as_str().unwrap_or("").trim_start_matches('/').to_string();
                let mut v: Vec<String> = ctx.vault.list_items().await.map_err(|e| e.to_string())?.into_iter().map(|n| n.title).filter(|t| t.trim_start_matches('/').starts_with(&p)).collect();
                v.sort();
                Ok(json!(v))
            }
            "search" => {
                let hits = ctx.vault.search(s("query")?, a["limit"].as_u64().unwrap_or(8).clamp(1, 30) as usize).await.map_err(|e| e.to_string())?;
                Ok(json!(hits.iter().map(|x| json!({"title": x.title, "score": x.score, "snippet": x.snippet})).collect::<Vec<_>>()))
            }
            "kv-get" => Ok(ctx.store.kv_get("lisp", s("key")?).await?.unwrap_or(Value::Null)),
            "kv-set" => {
                need(self.cfg.write, "write")?;
                if a["value"].to_string().len() > 100_000 || s("key")?.len() > 200 {
                    return Err("too large for the store".into());
                }
                ctx.store.kv_set("lisp", s("key")?, &a["value"]).await?;
                Ok(a["value"].clone())
            }
            "ask" => {
                need(self.cfg.tools, "tools")?;
                crate::turn::before_step()?;
                let mut m = vec![];
                if let Some(x) = a["system"].as_str() {
                    m.push(json!({"role": "system", "content": x}));
                }
                m.push(json!({"role": "user", "content": s("prompt")?}));
                let r = self.agent.llm.chat_with(&m, None, Some(self.agent.cfg.max_tokens), &crate::turn::chat_opts()).await.map_err(|f| format!("no model answered: {}", f.error))?;
                Ok(json!(crate::agent::visible_text(r.message["content"].as_str().unwrap_or(""))))
            }
            "decide" => {
                need(self.cfg.tools, "tools")?;
                crate::turn::before_step()?;
                crate::router::run(&self.agent, &a).await
            }
            other => Err(format!("unknown call `{other}`")),
        }
    }
}

impl Host for Vault {
    fn call(&self, op: &str, a: Value) -> Result<Value, String> {
        self.calls.set(self.calls.get() + 1);
        if self.calls.get() > self.cfg.max_calls {
            return Err(format!("more than {} calls (scripts.max_calls)", self.cfg.max_calls));
        }
        let left = self.until.saturating_duration_since(Instant::now());
        self.h.block_on(async { tokio::time::timeout(left, self.go(op, a)).await }).unwrap_or_else(|_| Err("out of time".into()))
    }
    fn stopped(&self) -> bool {
        crate::turn::current().slice.is_some_and(|s| s.stop.load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// The program in a note: its ```lisp fences, or the whole note.
pub fn code_of(note: &str) -> String {
    let (mut out, mut on, mut any) = (String::new(), false, false);
    for line in note.lines() {
        let t = line.trim_start();
        if let Some(info) = t.strip_prefix("```") {
            on = !on && ["lisp", "jl", "scheme", "clojure"].contains(&info.trim().to_lowercase().as_str());
            any |= on;
            out.push('\n');
        } else {
            // Lines outside a fence become empty ones, so an error names the note's own line.
            if on {
                out.push_str(line);
            }
            out.push('\n');
        }
    }
    if any {
        out
    } else {
        note.to_string()
    }
}

/// Run `code`. `pure`: no tools, notes or clock.
pub async fn run(agent: &Arc<Agent>, cfg: &ScriptConfig, code: String, args: Value, pure: bool, fuel: Option<u64>) -> LispReport {
    if code.len() > 200_000 {
        return LispReport::failed("the program is longer than 200 kB".into());
    }
    let fuel = fuel.unwrap_or(DEFAULT_FUEL).clamp(1, MAX_FUEL);
    let (agent, cfg, h, turn) = (agent.clone(), cfg.clone(), tokio::runtime::Handle::current(), crate::turn::current());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let t = std::thread::Builder::new().name("lisp".into()).stack_size(STACK).spawn(move || {
        let r = crate::turn::sync_scope(turn, || {
            let host: Option<Box<dyn Host>> = if pure { None } else { Some(Box::new(Vault { agent, cfg, h, until: Instant::now() + CLOCK, calls: Cell::new(0) })) };
            run_here(&code, &args, pure, fuel, host)
        });
        let _ = tx.send(r);
    });
    if let Err(e) = t {
        return LispReport::failed(format!("no thread for the program: {e}"));
    }
    rx.await.unwrap_or_else(|_| LispReport::failed("the program's thread ended without an answer".into()))
}

pub struct LispTool {
    pub agent: Weak<Agent>,
    pub cfg: ScriptConfig,
}

#[async_trait]
impl Tool for LispTool {
    fn name(&self) -> &str {
        "lisp"
    }
    fn description(&self) -> &str {
        "Run a Jade Lisp program (Scheme/Clojure style): exact sums, sorting, rules, small languages, and several tool calls in one go. Give `code`, or `file` (a note, e.g. Jade/Lisp/x.jl). Forms: define, lambda/fn, let, let*, letrec, named let, if, cond, case, when, and, or, while, begin, set!, try/catch, defmacro, ->, ->>. Maps {:a 1} with (:a m), get, assoc, update. (builtins) lists all functions. Tools: (tool/NAME :arg value), (jade/ask \"...\"), (read-file \"note\"). Untrusted programs: (dsl-run (make-dsl {:verb f}) text 10000). `args` holds the arguments. pure: true = no tools or notes."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"code":{"type":"string"},"file":{"type":"string"},"args":{"description":"JSON, bound to `args`"},"pure":{"type":"boolean"},"fuel":{"type":"integer","description":"step limit, default 2000000"}}})
    }
    async fn call(&self, a: &Value, c: &ToolCtx) -> Result<String, String> {
        let agent = self.agent.upgrade().ok_or("the agent is shutting down")?;
        let code = match (a["code"].as_str(), a["file"].as_str()) {
            (Some(c), _) => c.to_string(),
            (None, Some(f)) => code_of(&note_by_path(&c.vault, f).await?.ok_or_else(|| format!("no note at `{f}`"))?.content),
            _ => return Err("give `code` or `file`".into()),
        };
        let r = run(&agent, &self.cfg, code, a["args"].clone(), a["pure"].as_bool().unwrap_or(false), a["fuel"].as_u64()).await;
        if r.ok {
            Ok(r.text())
        } else {
            Err(r.text())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl Host for Fake {
        fn call(&self, op: &str, a: Value) -> Result<Value, String> {
            match op {
                "load" => Ok(json!("(define (twice x) (* 2 x))")),
                "tool" if a["name"] == "bad" => Err("no".into()),
                _ => Ok(json!({"op": op, "a": a})),
            }
        }
    }

    fn go(code: &str, pure: bool, fuel: u64) -> (LispReport, usize) {
        let code = code.to_string();
        std::thread::Builder::new().stack_size(STACK).spawn(move || {
            let host: Option<Box<dyn Host>> = if pure { None } else { Some(Box::new(Fake)) };
            let r = run_here(&code, &json!({"n": 3}), pure, fuel, host);
            (r, CELLS.with(Cell::get))
        }).unwrap().join().unwrap()
    }
    fn ev(code: &str) -> String {
        let (r, left) = go(code, false, DEFAULT_FUEL);
        assert_eq!(left, 0, "data left over after: {code}");
        r.result.unwrap_or_else(|| format!("ERR {}", r.error.unwrap()))
    }

    #[test]
    fn the_language() {
        for (code, want) in [
            ("(+ 1 2 (* 3 4))", "15"),
            ("(/ 1 4)", "0.25"),
            ("(:n args)", "3"),
            ("'(1 \"a\" :k x)", "(1 \"a\" :k x)"),
            ("[1 (+ 1 1)]", "(1 2)"),
            ("{:b (+ 1 1) :a 1}", "{:a 1 :b 2}"),
            ("(define (f x . r) (list x r)) (f 1 2 3)", "(1 (2 3))"),
            ("(let ((a 1) (b 2)) (+ a b))", "3"),
            ("(let [a 1 b 2] (+ a b))", "3"),
            ("(let* ((a 1) (b (+ a 1))) b)", "2"),
            ("(letrec ((e? (lambda (n) (if (= n 0) #t (o? (- n 1))))) (o? (lambda (n) (if (= n 0) #f (e? (- n 1)))))) (e? 101))", "#f"),
            ("(let loop ((i 0) (s 0)) (if (> i 100000) s (loop (+ i 1) (+ s i))))", "5000050000"),
            ("(define (sum n) (if (= n 0) 0 (+ n (sum (- n 1))))) (sum 3000)", "4501500"),
            ("(cond (#f 1) ((= 1 1) 2) (else 3))", "2"),
            ("(case 3 ((1 2) :low) ((3 4) :mid) (else :high))", ":mid"),
            ("(define i 0) (while (< i 5) (set! i (+ i 1))) i", "5"),
            ("(defmacro unless2 (c . b) `(if ,c nil (begin ,@b))) (unless2 #f 1 2)", "2"),
            ("`(1 ,(+ 1 1) ,@(list 3 4))", "(1 2 3 4)"),
            ("(-> 5 (- 1) (* 2))", "8"),
            ("(->> (range 6) (filter even?) (map (fn (x) (* x x))) (reduce +))", "20"),
            ("(sort '(3 1 2) >)", "(3 2 1)"),
            ("(sort-by :a [{:a 2} {:a 1}])", "({:a 1} {:a 2})"),
            ("(try (error \"bad\" 7) (catch e (error-message e)))", "\"bad 7\""),
            ("(try (raise 42) (catch e e) (finally (print \"x\")))", "42"),
            ("(try (car 5) (catch e (:line e)))", "1"),
            ("(get-in {:a [1 {:b 9}]} [:a 1 :b])", "9"),
            ("(update {:a 1} :a + 5)", "{:a 6}"),
            ("(json-string (json-parse \"{\\\"a\\\":[1,2.5,null]}\"))", "\"{\\\"a\\\":[1,2.5,null]}\""),
            ("(regex-match \"(\\\\d+)-(\\\\d+)\" \"x 12-34\")", "(\"12-34\" \"12\" \"34\")"),
            ("(format \"~a is ~s~~\" \"a\" \"b\")", "\"a is \\\"b\\\"~\""),
            ("(load \"lib\") (twice 4)", "8"),
            ("(eval '(+ 1 2))", "3"),
            ("(keys {-2 1 10 2 3 3})", "(-2 3 10)"),
            ("(string-split \"a,b\" \",\")", "(\"a\" \"b\")"),
            ("(let ((x 1)) (define (g) x) (set! x 5) (g))", "5"),
            ("(rest nil)", "nil"),
            ("(get-in (tool/weather :city \"Bay City\") [:a :args :city])", "\"Bay City\""),
        ] {
            assert_eq!(ev(code), want, "{code}");
        }
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(ev("(define x 1)\n(+ x\n  (nope 1))"), "ERR line 3: `nope` is not defined");
        assert!(ev("(+ 1\n(").starts_with("ERR line 2: the bracket opened on line 2"));
        assert!(ev("(car 1 2)").contains("car got 2"));
        assert!(ev("(tool/bad)").ends_with("no"));
        assert!(ev(")").contains("without an opening"));
        assert!(ev("(/ 1 0)").contains("division by zero"));
    }

    #[test]
    fn limits_cannot_be_caught_or_crash_the_app() {
        for (code, want) in [
            ("(try (let loop () (loop)) (catch e 1))", "out of fuel"),
            ("(try (while #t) (catch e 1) (finally (print 1)))", "out of fuel"),
            ("(define (f n) (+ 1 (f n))) (try (f 1) (catch e 1))", "nested more than"),
            ("(define x nil) (while #t (set! x (list x)))", "nested more than"),
            ("(define x {}) (while #t (set! x {:x x}))", "nested more than"),
            ("(define x (range 100000)) (define y nil) (while #t (set! y (cons (append x x) y)))", "out of"),
            ("(define x '(1)) (define i 0) (while (< i 60) (set! x (list x x)) (set! i (+ i 1))) (= x (list x x))", "ERR"),
            ("(define x \"aaaaaaaaaaaaaaaa\") (while #t (set! x (str x x)))", "1 MB"),
            ("(defmacro m () '(m)) (m)", "out of fuel"),
            ("(define x '(1)) (define i 0) (while (< i 60) (set! x (list x x)) (set! i (+ i 1))) x", "too long"),
        ] {
            let r = ev(code);
            assert!(r.starts_with("ERR") || want == "ERR", "{code}: {r}");
            assert!(r.contains(want) || want == "ERR", "{code}: {r}");
        }
        let deep = "(".repeat(50_000);
        assert!(ev(&deep).contains("nests more than"));
    }

    #[test]
    fn long_closure_chains_are_dropped_without_recursion() {
        assert_eq!(ev("(define f (lambda () 1)) (define i 0) (while (< i 100000) (set! f ((lambda (g) (lambda () g)) f)) (set! i (+ i 1))) i"), "100000");
    }

    #[test]
    fn a_sandbox_reaches_nothing_it_was_not_given() {
        let dsl = |p: &str| ev(&format!("(define secret 7) (define seen nil) (define lang (make-dsl {{:double (lambda (x) (* 2 x)) :ask (lambda () (tool/x))}} :pure)) (try (dsl-run lang {} 5000) (catch e (error-message e)))", json!(p)));
        assert_eq!(dsl("(double 4)"), "8");
        for p in ["secret", "(tool/weather)", "(read-file \"a\")", "(jade/ask \"x\")", "(jade/tool \"x\")", "(eval '(tool/weather))", "(eval 'secret)", "(now)", "(dsl-run (make-dsl {}) \"(read-file 1)\")"] {
            assert!(dsl(p).contains("not defined"), "{p}: {}", dsl(p));
        }
        assert!(dsl("(load \"lib\")").contains("not available"));
        assert_eq!(dsl("(let loop () (loop))"), "\"the program used up its steps\"");
        // A verb it was given may reach out; that is the owner of the language's choice.
        assert!(dsl("(ask)").contains(":op"));
    }

    #[test]
    fn pure_runs_have_no_tools() {
        for p in ["(tool/x)", "(read-file \"a\")", "(now)"] {
            let (r, _) = go(p, true, 1000);
            assert!(r.error.unwrap().contains("not defined"), "{p}");
        }
    }

    #[test]
    fn code_in_fences_keeps_its_line_numbers() {
        assert_eq!(code_of("# T\n```lisp\n(a)\n```\ntext").trim(), "(a)");
        assert_eq!(code_of("# T\n```lisp\n(a)\n```").lines().position(|l| l == "(a)"), Some(2));
        assert_eq!(code_of("(b)"), "(b)");
    }

    #[test]
    fn number_keys_order_like_numbers() {
        for x in [-5.5, -1.0, 0.0, 0.1, 3.0, 1e9] {
            assert_eq!(key_num(num_key(x)), x);
        }
        assert!(num_key(-5.5) < num_key(-1.0) && num_key(-1.0) < num_key(0.0) && num_key(0.0) < num_key(0.1));
    }
}
