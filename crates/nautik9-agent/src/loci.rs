//! The vault map: a room Mack and the owner walk together, used as a memory palace (Jade Vault 2.24
//! "Vault Loci", the `vault_map` tool). The place names and ids follow Jade's protocol; the room, the
//! drawing and the code are NautiK9's own.
//!
//! The room lives here, not in the page, so `look`, `goto` and `remember` work while the map is
//! closed. The page draws the state, animates the walk and reports where the owner moved; the owner's
//! own input always wins over a walk Mack started.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};

use crate::store::Store;
use crate::tools::{Tool, ToolCtx};

/// `#` wall, `.` floor, a letter = the desk of a place (you stand next to it).
pub const ROOM: [&str; 17] = [
    "#############################",
    "#A..........#V#..........S..#",
    "#...........#.#.............#",
    "#...........................#",
    "#####.####.........####.#####",
    "#...........................#",
    "#...........................#",
    "#T..........................#",
    "#............#####.........D#",
    "#............#...#..........#",
    "#...........................#",
    "#...........................#",
    "#####.####.........####.#####",
    "#...........................#",
    "#B.......L.................C#",
    "#.............G.........F...#",
    "#############################",
];
const ARCHIVE: (usize, usize) = (15, 9);

/// (letter, id, name, what it is for)
pub const PLACES: [(char, &str, &str, &str); 11] = [
    ('V', "vault", "Core Vault", "the most important things"),
    ('A', "agents", "Agent Bay", "models, the router, helpers"),
    ('T', "tools", "Tool Shed", "tools, skills, servers"),
    ('B', "bench", "Workbench", "work in progress"),
    ('X', "archive", "Archive", "finished things, old chats"),
    ('S', "stacks", "The Stacks", "facts, notes, documents"),
    ('F', "fleet", "Fleet Console", "other devices"),
    ('C', "comms", "Comms Desk", "people, messages"),
    ('D', "deck", "Schedule Deck", "reminders, routines"),
    ('L', "lockers", "Trajectory Lockers", "past runs, ratings"),
    ('G', "gate", "The Gate", "the outside world, links"),
];

const PER_PLACE: usize = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Memory {
    pub id: u64,
    pub text: String,
    pub at: String,
    pub by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Map {
    pub x: usize,
    pub y: usize,
    /// The walk being shown, and a number that grows with each one.
    pub path: Vec<(usize, usize)>,
    pub walk: u64,
    pub light: String,
    pub say: String,
    pub said: u64,
    pub open: Option<String>,
    pub opened: u64,
    pub memories: BTreeMap<String, Vec<Memory>>,
    pub next_id: u64,
}

impl Default for Map {
    fn default() -> Self {
        Map { x: 14, y: 6, path: vec![], walk: 0, light: "lit".into(), say: String::new(), said: 0, open: None, opened: 0, memories: BTreeMap::new(), next_id: 1 }
    }
}

fn cell(x: usize, y: usize) -> char {
    if (x, y) == ARCHIVE {
        return 'X';
    }
    ROOM.get(y).and_then(|r| r.as_bytes().get(x)).map(|b| *b as char).unwrap_or('#')
}

pub fn free(x: usize, y: usize) -> bool {
    cell(x, y) == '.'
}

pub fn desk(id: &str) -> Result<(usize, usize), String> {
    let low = id.trim().to_lowercase();
    let c = PLACES.iter().find(|p| p.1 == low || p.2.to_lowercase() == low).map(|p| p.0).ok_or_else(|| format!("no place `{id}`; places: {}", PLACES.map(|p| p.1).join(", ")))?;
    (0..ROOM.len()).flat_map(|y| (0..ROOM[0].len()).map(move |x| (x, y))).find(|&(x, y)| cell(x, y) == c).ok_or_else(|| format!("`{id}` is not on the map"))
}

fn id_of(name: &str) -> Result<&'static str, String> {
    let low = name.trim().to_lowercase();
    PLACES.iter().find(|p| p.1 == low || p.2.to_lowercase() == low).map(|p| p.1).ok_or_else(|| format!("no place `{name}`"))
}

/// Shortest walk from `a` to the nearest free cell beside `b` (or `b` itself when free).
pub fn walk(a: (usize, usize), b: (usize, usize)) -> Option<Vec<(usize, usize)>> {
    let at = |p: (usize, usize)| if free(b.0, b.1) { p == b } else { p.0.abs_diff(b.0) + p.1.abs_diff(b.1) == 1 };
    let (w, h) = (ROOM[0].len(), ROOM.len());
    let mut from = vec![None; w * h];
    let mut q = VecDeque::from([a]);
    from[a.1 * w + a.0] = Some(a);
    while let Some(p) = q.pop_front() {
        if at(p) {
            let mut out = vec![p];
            let mut c = p;
            while c != a {
                c = from[c.1 * w + c.0]?;
                out.push(c);
            }
            out.reverse();
            return Some(out);
        }
        for (dx, dy) in [(0i32, -1i32), (1, 0), (0, 1), (-1, 0)] {
            let n = ((p.0 as i32 + dx) as usize, (p.1 as i32 + dy) as usize);
            if free(n.0, n.1) && from[n.1 * w + n.0].is_none() {
                from[n.1 * w + n.0] = Some(p);
                q.push_back(n);
            }
        }
    }
    None
}

fn direction(a: (usize, usize), b: (usize, usize)) -> &'static str {
    let (dx, dy) = (b.0 as i32 - a.0 as i32, b.1 as i32 - a.1 as i32);
    let ns = if dy.abs() * 2 < dx.abs() { 0 } else { dy.signum() };
    let ew = if dx.abs() * 2 < dy.abs() { 0 } else { dx.signum() };
    match (ns, ew) {
        (-1, 0) => "north",
        (1, 0) => "south",
        (0, 1) => "east",
        (0, -1) => "west",
        (-1, 1) => "north-east",
        (-1, -1) => "north-west",
        (1, 1) => "south-east",
        (1, -1) => "south-west",
        _ => "here",
    }
}

impl Map {
    pub fn at_place(&self) -> Option<&'static str> {
        PLACES.iter().find(|p| desk(p.1).is_ok_and(|d| d.0.abs_diff(self.x) + d.1.abs_diff(self.y) == 1)).map(|p| p.1)
    }

    pub fn look(&self) -> String {
        let mut o = String::from("The vault map (north is up, M = you, letters = places):\n");
        for y in 0..ROOM.len() {
            o.extend((0..ROOM[0].len()).map(|x| if (x, y) == (self.x, self.y) { 'M' } else { cell(x, y) }));
            o.push('\n');
        }
        for (c, id, name, what) in PLACES {
            let d = desk(id).unwrap_or((0, 0));
            let far = walk((self.x, self.y), d).map(|p| p.len() - 1);
            let n = self.memories.get(id).map_or(0, Vec::len);
            o.push_str(&format!("{c} {id} ({name}: {what}): {}, {} steps, {n} memories\n", direction((self.x, self.y), d), far.map(|f| f.to_string()).unwrap_or_else(|| "?".into())));
        }
        o.push_str(&format!("Light: {}.{}", self.light, self.at_place().map(|p| format!(" You are at {p}.")).unwrap_or_default()));
        o
    }

    fn go(&mut self, to: (usize, usize)) -> Result<usize, String> {
        let p = walk((self.x, self.y), to).ok_or("there is no way to that spot")?;
        let n = p.len() - 1;
        (self.x, self.y) = *p.last().unwrap();
        self.path = p;
        self.walk += 1;
        Ok(n)
    }

    /// One command, from Mack (`mack`) or the owner (`owner`).
    pub fn cmd(&mut self, a: &Value, by: &str) -> Result<String, String> {
        let text = |k: &str| a[k].as_str().map(str::trim).filter(|s| !s.is_empty());
        let place = || text("place").or(text("locus")).ok_or_else(|| "missing `place`".to_string()).and_then(id_of);
        match a["action"].as_str().ok_or("missing `action`")? {
            "look" => Ok(self.look()),
            "goto" | "open" => {
                let open = a["action"] == "open";
                if let (false, Some(x), Some(y)) = (open, a["x"].as_u64(), a["y"].as_u64()) {
                    if !free(x as usize, y as usize) {
                        return Err("that spot is not floor".into());
                    }
                    return self.go((x as usize, y as usize)).map(|n| format!("walked {n} steps"));
                }
                let id = place()?;
                let n = self.go(desk(id)?)?;
                if open {
                    self.open = Some(id.into());
                    self.opened += 1;
                }
                Ok(format!("walked {n} steps to {id}{}", if open { " and opened it" } else { "" }))
            }
            "close" => {
                self.open = None;
                self.opened += 1;
                Ok("closed".into())
            }
            // The owner walked: their position stands and any walk of Mack's ends.
            "at" if by == "owner" => {
                let (Some(x), Some(y)) = (a["x"].as_u64(), a["y"].as_u64()) else { return Err("need x and y".into()) };
                if !free(x as usize, y as usize) {
                    return Err("that spot is not floor".into());
                }
                (self.x, self.y) = (x as usize, y as usize);
                self.path.clear();
                self.walk += 1;
                Ok("ok".into())
            }
            "say" => {
                self.say = text("text").ok_or("missing `text`")?.chars().take(160).collect();
                self.said += 1;
                Ok("said".into())
            }
            "light" => {
                let p = text("preset").unwrap_or("lit");
                if !["lit", "dim", "black"].contains(&p) {
                    return Err("preset must be lit, dim or black".into());
                }
                self.light = p.into();
                Ok(format!("the light is {p}"))
            }
            "remember" => {
                let id = match place() {
                    Ok(p) => p,
                    Err(e) => self.at_place().ok_or(e)?,
                };
                let t: String = text("text").ok_or("missing `text`")?.chars().take(240).collect();
                let m = Memory { id: self.next_id, text: t, at: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(), by: by.into() };
                self.next_id += 1;
                let v = self.memories.entry(id.into()).or_default();
                v.push(m);
                let over = v.len().saturating_sub(PER_PLACE);
                let gone: Vec<String> = v.drain(..over).map(|m| m.text).collect();
                Ok(format!("pinned at {id} (memory {}){}", self.next_id - 1, if gone.is_empty() { String::new() } else { format!("; the oldest one dropped off: {}", gone.join(" | ")) }))
            }
            "recall" => {
                let only = place().ok();
                let q = text("query").map(str::to_lowercase);
                let o: Vec<String> = self.memories.iter().filter(|(p, _)| only.is_none_or(|x| x == p.as_str())).flat_map(|(p, v)| v.iter().map(move |m| (p, m))).filter(|(_, m)| q.as_ref().is_none_or(|q| m.text.to_lowercase().contains(q))).map(|(p, m)| format!("{p} #{}: {} ({}, {})", m.id, m.text, m.by, m.at)).collect();
                Ok(if o.is_empty() { "no memories there".into() } else { o.join("\n") })
            }
            "forget" => {
                let id = a["id"].as_u64().ok_or("missing `id`")?;
                for v in self.memories.values_mut() {
                    if let Some(i) = v.iter().position(|m| m.id == id) {
                        if by == "mack" && v[i].by == "owner" {
                            return Err("the owner pinned that one; ask them to remove it".into());
                        }
                        return Ok(format!("forgot: {}", v.remove(i).text));
                    }
                }
                Err(format!("no memory {id}"))
            }
            other => Err(format!("unknown action `{other}`")),
        }
    }
}

pub async fn get(s: &Store) -> Result<Map, String> {
    s.kv_get("loci", "map").await?.map(|v| serde_json::from_value(v).map_err(|e| format!("map: {e}"))).transpose().map(Option::unwrap_or_default)
}

pub async fn command(s: &Store, a: &Value, by: &str) -> Result<(String, Map), String> {
    s.kv_update("loci", "map", |v| {
        let mut m: Map = v.map(|v| serde_json::from_value(v).map_err(|e| format!("map: {e}"))).transpose()?.unwrap_or_default();
        // A place redrawn into a wall in a later version: start in the middle again.
        if !free(m.x, m.y) {
            (m.x, m.y) = (Map::default().x, Map::default().y);
        }
        let said = m.cmd(a, by)?;
        Ok((json!(m), (said, m)))
    })
    .await
}

pub struct VaultMapTool;

#[async_trait]
impl Tool for VaultMapTool {
    fn name(&self) -> &str {
        "vault_map"
    }
    fn description(&self) -> &str {
        "The vault map: a room you and the user share, used as a memory palace. Actions: look (text map, direction and steps to each place), goto (place, or x and y), open (place), close, say (text: a speech bubble), light (preset lit|dim|black), remember (place, text up to 240 characters), recall (place?, query?), forget (id). Never pin passwords, keys or private data: anyone with the app can read them."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"action":{"type":"string","enum":["look","goto","open","close","say","light","remember","recall","forget"]},"place":{"type":"string","enum":PLACES.map(|p| p.1)},"x":{"type":"integer"},"y":{"type":"integer"},"text":{"type":"string"},"preset":{"type":"string"},"query":{"type":"string"},"id":{"type":"integer"}},"required":["action"]})
    }
    async fn call(&self, a: &Value, c: &ToolCtx) -> Result<String, String> {
        command(&c.store, a, "mack").await.map(|(s, _)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_is_sound_and_every_place_can_be_reached() {
        assert!(ROOM.iter().all(|r| r.len() == ROOM[0].len()));
        let m = Map::default();
        assert!(free(m.x, m.y));
        for a in PLACES {
            for b in PLACES {
                let start = *walk((m.x, m.y), desk(a.1).unwrap()).unwrap().last().unwrap();
                assert!(walk(start, desk(b.1).unwrap()).is_some(), "{} to {}", a.1, b.1);
            }
        }
    }

    #[test]
    fn walking_steps_one_cell_at_a_time() {
        let mut m = Map::default();
        m.cmd(&json!({"action":"goto","place":"archive"}), "mack").unwrap();
        assert!(m.path.windows(2).all(|w| w[0].0.abs_diff(w[1].0) + w[0].1.abs_diff(w[1].1) == 1));
        assert_eq!(m.at_place(), Some("archive"));
        assert!(m.look().contains("You are at archive"));
        assert!(m.cmd(&json!({"action":"goto","x":0,"y":0}), "mack").is_err());
        assert!(m.cmd(&json!({"action":"goto","place":"moon"}), "mack").is_err());
    }

    #[test]
    fn the_owner_wins_over_a_walk() {
        let mut m = Map::default();
        m.cmd(&json!({"action":"goto","place":"gate"}), "mack").unwrap();
        let w = m.walk;
        m.cmd(&json!({"action":"at","x":5,"y":5}), "owner").unwrap();
        assert!(m.path.is_empty() && m.walk > w && (m.x, m.y) == (5, 5));
        assert!(m.cmd(&json!({"action":"at","x":6,"y":5}), "mack").is_err());
    }

    #[test]
    fn memories_are_capped_searched_and_protected() {
        let mut m = Map::default();
        for i in 0..PER_PLACE + 1 {
            m.cmd(&json!({"action":"remember","place":"stacks","text":format!("fact {i}")}), "mack").unwrap();
        }
        assert_eq!(m.memories["stacks"].len(), PER_PLACE);
        assert!(!m.cmd(&json!({"action":"recall","query":"fact 0"}), "mack").unwrap().contains("fact 0"));
        assert!(m.cmd(&json!({"action":"recall","place":"stacks","query":"FACT 30"}), "mack").unwrap().contains("fact 30"));
        m.cmd(&json!({"action":"remember","place":"vault","text":"mine"}), "owner").unwrap();
        let id = m.memories["vault"][0].id;
        assert!(m.cmd(&json!({"action":"forget","id":id}), "mack").is_err());
        assert!(m.cmd(&json!({"action":"forget","id":id}), "owner").is_ok());
        let long = "é".repeat(500);
        m.cmd(&json!({"action":"remember","place":"vault","text":long}), "owner").unwrap();
        assert_eq!(m.memories["vault"][0].text.chars().count(), 240);
    }
}
