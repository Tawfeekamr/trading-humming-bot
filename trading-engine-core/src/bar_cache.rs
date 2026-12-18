//! Shared bar buffer cache accessible by both the Engine and HTTP API.
//!
//! Uses `Arc<RwLock<...>>` so the engine can write bars from the WebSocket
//! event loop while the API handler reads them concurrently — no contention
//! issue because writes are tiny and rare (~1/min per pair).

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::models::bar::Bar;

/// Maximum bars kept per symbol (rolling window).
pub const MAX_BARS_PER_PAIR: usize = 500;

/// Bar length in ms for a Binance interval ("1m", "5m", "1h", "4h", "1d", "1w").
pub fn interval_ms(tf: &str) -> Option<i64> {
    let (num, unit) = tf.split_at(tf.len().checked_sub(1)?);
    let n: i64 = num.parse().ok()?;
    let unit_ms = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return None,
    };
    Some(n * unit_ms)
}

/// Only bars that have closed by `now_ms`. A REST kline response ends with the
/// still-open bar, whose high/low/close are partial; feeding it to the
/// indicators as if closed skewed them (Dec 2026 audit D6).
pub fn closed_only(bars: Vec<Bar>, now_ms: i64, interval_ms: i64) -> Vec<Bar> {
    bars.into_iter().filter(|b| b.timestamp + interval_ms <= now_ms).collect()
}

/// Thread-safe, cloneable bar cache shared between Engine and AppState.
#[derive(Clone)]
pub struct BarCache {
    inner: Arc<RwLock<HashMap<String, Vec<Bar>>>>,
}

impl BarCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Replace the vector for a given key (used by preload).
    pub async fn set(&self, key: String, bars: Vec<Bar>) {
        let mut map = self.inner.write().await;
        map.insert(key, bars);
    }

    /// Append a closed bar and trim to `MAX_BARS_PER_PAIR`.
    /// Cheap — no `await` inside the guard beyond the initial lock.
    pub async fn push_closed_bar(&self, key: String, bar: Bar) {
        let mut map = self.inner.write().await;
        let v = map.entry(key).or_default();
        // A bar already in the series (e.g. backfilled over REST just before
        // the WS close arrived) is not appended twice.
        if v.last().map_or(false, |last| bar.timestamp <= last.timestamp) {
            return;
        }
        v.push(bar);
        if v.len() > MAX_BARS_PER_PAIR {
            v.drain(0..v.len() - MAX_BARS_PER_PAIR);
        }
    }

    /// Open time of the newest bar for `key` (exact key).
    pub async fn last_timestamp(&self, key: &str) -> Option<i64> {
        self.inner.read().await.get(key).and_then(|v| v.last()).map(|b| b.timestamp)
    }

    /// Append the bars newer than the newest one held (in time order), so a gap
    /// left by a restart or a missed WS close is filled (Dec 2026 audit D6).
    pub async fn merge_newer(&self, key: String, mut bars: Vec<Bar>) -> usize {
        bars.sort_by_key(|b| b.timestamp);
        let mut map = self.inner.write().await;
        let v = map.entry(key).or_default();
        let mut last = v.last().map(|b| b.timestamp);
        let mut added = 0;
        for b in bars {
            if last.map_or(true, |t| b.timestamp > t) {
                last = Some(b.timestamp);
                v.push(b);
                added += 1;
            }
        }
        if v.len() > MAX_BARS_PER_PAIR {
            v.drain(0..v.len() - MAX_BARS_PER_PAIR);
        }
        added
    }

    /// Lookup with dash/no-dash fallback. Returns up to `limit` most recent.
    pub async fn get(&self, symbol: &str, limit: usize) -> Vec<Bar> {
        let map = self.inner.read().await;
        let v = map
            .get(symbol)
            .or_else(|| map.get(&symbol.replace('-', "")))
            .or_else(|| {
                let with_dash = insert_dash(symbol);
                map.get(&with_dash)
            });
        match v {
            None => Vec::new(),
            Some(bars) => {
                let start = bars.len().saturating_sub(limit);
                bars[start..].to_vec()
            }
        }
    }

    /// Snapshot all entries — used by `save_bar_buffers` persistence.
    pub async fn snapshot(&self) -> HashMap<String, Vec<Bar>> {
        self.inner.read().await.clone()
    }

    /// Bulk load — used by `load_bar_buffers` at startup.
    ///
    /// Deduplicates entries that differ only by dash (e.g. "ETHUSDT" vs
    /// "ETH-USDT") by merging them under the config-format key and keeping
    /// the larger bar set. This handles cache files written before the
    /// symbol-normalization fix that stored bars under raw WebSocket keys.
    pub async fn bulk_load(&self, entries: HashMap<String, Vec<Bar>>) {
        let mut merged: HashMap<String, Vec<Bar>> = HashMap::new();
        for (k, v) in entries {
            let normalized = insert_dash(&k);
            // Insert under the normalized key, keeping the larger set
            match merged.get(&normalized) {
                Some(existing) if existing.len() >= v.len() => {}
                _ => {
                    merged.insert(normalized, v);
                }
            }
        }
        let mut map = self.inner.write().await;
        for (k, v) in merged {
            map.insert(k, v);
        }
    }

    /// Check emptiness (used by replay gating).
    pub async fn is_empty(&self) -> bool {
        self.inner.read().await.is_empty()
    }

    /// Direct lookup by *exact* key (strategy tick / replay which already
    /// know the canonical config-key form). Avoids the fallback cost.
    pub async fn get_exact(&self, key: &str) -> Option<Vec<Bar>> {
        self.inner.read().await.get(key).cloned()
    }
}

/// Try to insert a dash before common quote currencies.
/// "DOGEUSDT" → "DOGE-USDT"
fn insert_dash(symbol: &str) -> String {
    for quote in &["USDT", "BUSD", "BTC", "ETH"] {
        if let Some(pos) = symbol.find(quote) {
            if pos > 0 && !symbol[..pos].ends_with('-') {
                return format!("{}-{}", &symbol[..pos], &symbol[pos..]);
            }
        }
    }
    symbol.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bar(ts: i64) -> Bar {
        Bar {
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: 1.0,
            timestamp: ts,
        }
    }

    #[tokio::test]
    async fn test_set_and_get_exact() {
        let cache = BarCache::new();
        cache
            .set("DOGE-USDT".into(), vec![make_bar(1), make_bar(2)])
            .await;
        let bars = cache.get_exact("DOGE-USDT").await.unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].timestamp, 1);
    }

    #[tokio::test]
    async fn test_get_with_no_dash_fallback() {
        let cache = BarCache::new();
        // Stored with dash, queried without
        cache
            .set("DOGE-USDT".into(), vec![make_bar(42)])
            .await;
        let bars = cache.get("DOGEUSDT", 10).await;
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].timestamp, 42);
    }

    #[tokio::test]
    async fn test_get_with_dash_fallback() {
        let cache = BarCache::new();
        // Stored without dash, queried with dash
        cache
            .set("DOGEUSDT".into(), vec![make_bar(99)])
            .await;
        let bars = cache.get("DOGE-USDT", 10).await;
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].timestamp, 99);
    }

    #[tokio::test]
    async fn test_push_trims_to_max() {
        let cache = BarCache::new();
        for i in 0..(MAX_BARS_PER_PAIR + 10) {
            cache.push_closed_bar("TEST".into(), make_bar(i as i64)).await;
        }
        let bars = cache.get_exact("TEST").await.unwrap();
        assert_eq!(bars.len(), MAX_BARS_PER_PAIR);
        // Oldest bar should be trimmed
        assert_eq!(bars[0].timestamp, 10);
    }

    #[tokio::test]
    async fn test_limit_returns_tail() {
        let cache = BarCache::new();
        for i in 0..10 {
            cache.push_closed_bar("TEST".into(), make_bar(i as i64)).await;
        }
        let bars = cache.get("TEST", 3).await;
        assert_eq!(bars.len(), 3);
        assert_eq!(bars[0].timestamp, 7);
        assert_eq!(bars[2].timestamp, 9);
    }

    #[tokio::test]
    async fn test_snapshot_round_trip() {
        let cache = BarCache::new();
        cache
            .set("A".into(), vec![make_bar(1)])
            .await;
        let snap = cache.snapshot().await;
        assert_eq!(snap.len(), 1);
        // Bulk load into a fresh cache
        let cache2 = BarCache::new();
        cache2.bulk_load(snap).await;
        assert_eq!(cache2.get_exact("A").await.unwrap().len(), 1);
    }

    #[test]
    fn test_insert_dash() {
        assert_eq!(insert_dash("DOGEUSDT"), "DOGE-USDT");
        assert_eq!(insert_dash("BTCUSDT"), "BTC-USDT");
        assert_eq!(insert_dash("ETHBTC"), "ETH-BTC");
        assert_eq!(insert_dash("DOGE-USDT"), "DOGE-USDT"); // already has dash
    }
}

#[cfg(test)]
mod gap_tests {
    use super::*;

    fn bar(ts: i64) -> Bar { Bar::new(1.0, 1.0, 1.0, 1.0, 1.0, ts) }

    #[test]
    fn interval_parsing() {
        assert_eq!(interval_ms("1h"), Some(3_600_000));
        assert_eq!(interval_ms("5m"), Some(300_000));
        assert_eq!(interval_ms("1d"), Some(86_400_000));
        assert_eq!(interval_ms("x"), None);
        assert_eq!(interval_ms(""), None);
    }

    #[test]
    fn still_open_bar_is_dropped() {
        let h = 3_600_000;
        let bars = vec![bar(0), bar(h), bar(2 * h)];
        // at 2h+30m the bar opened at 2h is still open
        let kept = closed_only(bars, 2 * h + h / 2, h);
        assert_eq!(kept.iter().map(|b| b.timestamp).collect::<Vec<_>>(), vec![0, h]);
    }

    #[tokio::test]
    async fn merge_fills_gap_and_push_skips_duplicates() {
        let h = 3_600_000;
        let c = BarCache::new();
        c.set("BNB-USDT".into(), vec![bar(0), bar(h)]).await;
        // REST returns overlapping + missing bars, out of order
        let added = c.merge_newer("BNB-USDT".into(), vec![bar(3 * h), bar(h), bar(2 * h)]).await;
        assert_eq!(added, 2);
        c.push_closed_bar("BNB-USDT".into(), bar(3 * h)).await; // duplicate WS close
        c.push_closed_bar("BNB-USDT".into(), bar(4 * h)).await;
        let ts: Vec<i64> = c.get("BNB-USDT", 10).await.iter().map(|b| b.timestamp).collect();
        assert_eq!(ts, vec![0, h, 2 * h, 3 * h, 4 * h]);
        assert_eq!(c.last_timestamp("BNB-USDT").await, Some(4 * h));
    }
}
