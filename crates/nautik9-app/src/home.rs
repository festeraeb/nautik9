//! Names and ports of the home this build belongs to. They are not in the repository: the build takes them from
//! the file named by `NAUTIK9_HOME_JSON`, and from `home.example.json` (placeholders) without it.

use serde::Deserialize;
use std::sync::LazyLock;

/// A Nexus peer and a port it offers.
pub type At = (String, u16);

#[derive(Deserialize)]
pub struct Alarm {
    pub room: String,
    /// The only sender whose alarms count.
    pub door: String,
    /// The main machine first, then the one that takes over.
    pub homes: [At; 2],
}

#[derive(Deserialize)]
pub struct Home {
    pub hq: At,
    pub admission: At,
    pub alarm: Alarm,
    pub checkin_base: String,
    /// The peer that relays to the management controllers in `bmc` (machine, port on that peer).
    pub bmc_peer: String,
    pub bmc: Vec<At>,
}

pub static HOME: LazyLock<Home> = LazyLock::new(|| serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/home.json"))).expect("home.json was checked by the build"));

#[cfg(test)]
mod tests {
    #[test]
    fn the_built_in_file_is_complete() {
        assert!(!super::HOME.alarm.room.is_empty() && !super::HOME.bmc.is_empty());
    }
}
