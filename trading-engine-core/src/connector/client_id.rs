//! Exchange-legal client order ids.
//!
//! The engine tags every order "owner:{strategy}#{strategy_id}" so fills route
//! back to the right strategy. Binance only accepts `^[a-zA-Z0-9-_]{1,36}$`
//! and requires the id to be unique among open orders, so `:` / `#` got every
//! live order rejected and repeated ids (grid levels, untagged exits) collided.
//! The connector issues a legal, unique id per order and maps it back to the
//! engine tag on replies and fills.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_LEN: usize = 36;

/// "owner:2#trend_XRP-USDT_entry_3" + seq 17 → "o2-trend_XRP-USDT_entry_3-17"
/// (illegal characters replaced, body trimmed so the result is ≤ 36 chars).
pub fn to_exchange_id(tagged: &str, seq: u64) -> String {
    let body = tagged.replacen("owner:", "o", 1).replace('#', "-");
    let mut clean: String = body.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let suffix = format!("-{}", seq);
    let room = MAX_LEN.saturating_sub(suffix.len());
    if clean.len() > room {
        // keep the start (owner index) and the end (level / sequence detail)
        let head = room / 2;
        let tail = room - head;
        clean = format!("{}{}", &clean[..head], &clean[clean.len() - tail..]);
    }
    format!("{}{}", clean, suffix)
}

/// Issues exchange ids and remembers the engine tag for each.
#[derive(Default)]
pub struct ClientIdMap {
    seq: AtomicU64,
    map: Mutex<HashMap<String, String>>,
}

impl ClientIdMap {
    pub fn issue(&self, tagged: &str) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let id = to_exchange_id(tagged, seq);
        self.map.lock().unwrap().insert(id.clone(), tagged.to_string());
        id
    }

    /// Engine tag for an exchange id (unknown ids are returned unchanged).
    pub fn original(&self, exchange_id: &str) -> String {
        self.map.lock().unwrap().get(exchange_id).cloned().unwrap_or_else(|| exchange_id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legal(s: &str) -> bool {
        !s.is_empty() && s.len() <= MAX_LEN && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    #[test]
    fn engine_tags_become_legal_unique_ids() {
        for tag in ["owner:2#trend_XRP-USDT_entry_3", "owner:0#grid_DOGE-USDT_sell_4", "owner:3#",
                    "owner:12#a_very_long_strategy_client_id_that_goes_on_and_on_forever"] {
            let id = to_exchange_id(tag, 123456);
            assert!(legal(&id), "{tag} → {id}");
            assert!(id.starts_with('o'), "{id}");
        }
        assert_ne!(to_exchange_id("owner:3#", 1), to_exchange_id("owner:3#", 2), "repeated tags get unique ids");
    }

    #[test]
    fn map_round_trips() {
        let m = ClientIdMap::default();
        let id = m.issue("owner:2#trend_XRP-USDT_entry_3");
        assert_eq!(m.original(&id), "owner:2#trend_XRP-USDT_entry_3");
        assert_eq!(m.original("unknown"), "unknown");
    }
}
