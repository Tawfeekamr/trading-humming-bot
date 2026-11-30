pub mod grid;
pub mod trend;
pub mod trade_journal;
pub mod status_cache;
pub mod regime_cache;
pub mod routing_cache;

use async_trait::async_trait;
use anyhow::Result;
use std::collections::HashMap;
use crate::connector::types::{OrderRequest, Fill};
use crate::models::bar::Bar;
use crate::connector::types::OrderBook;
use crate::capital::CapitalManager;

/// Context provided to strategies on each tick
pub struct TickContext {
    pub order_book: OrderBook,
    pub recent_bars: Vec<Bar>,
    pub balances: HashMap<String, f64>,
    pub open_orders: Vec<OrderRequest>,
    pub regime: Option<MarketRegime>,
    /// Real ML regime confidence (0.0–1.0). Passed through from regime_cache
    /// instead of being fabricated per-regime. 0.0 when no regime data available.
    pub regime_confidence: f64,
    /// Optional provenance and freshness from the regime cache.
    pub regime_model_version: Option<String>,
    pub regime_artifact_sha256: Option<String>,
    pub regime_feature_contract_hash: Option<String>,
    pub regime_age_ms: Option<i64>,
    /// Routing decision visible at entry time for audit attribution.
    pub router_mode: Option<String>,
    pub router_action: Option<String>,
    pub router_engine: Option<String>,
    pub router_size_mult: Option<f64>,
    pub timestamp: i64,
    /// wired (strategies then size from their own config, uncapped).
    pub capital: Option<CapitalManager>,
    /// True while the engine replays historical bars to warm indicators on
    /// startup. Strategies must NOT open NEW positions/entries when set (they'd
    /// regenerate ghost trades on every restart); managing existing positions
    /// and warming indicators is fine.
    pub replay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MarketRegime {
    Ranging,
    Trending,
    Danger,
}

/// Status snapshot for Telegram reporting
#[derive(Debug, Clone, serde::Serialize)]
pub struct StrategyStatus {
    pub name: String,
    pub pair: String,
    pub state: String,
    pub pnl: f64,
    pub open_orders: usize,
    pub details: String,
}

/// Main strategy trait — all strategies implement this
#[async_trait]
pub trait Strategy: Send {
    fn name(&self) -> &str;
    fn trading_pair(&self) -> &str;

    async fn on_tick(&mut self, ctx: &TickContext) -> Result<Vec<OrderRequest>>;
    async fn on_fill(&mut self, fill: &Fill) -> Result<Vec<OrderRequest>>;
    async fn on_start(&mut self) -> Result<Vec<OrderRequest>>;
    async fn on_stop(&mut self) -> Result<()>;

    fn status(&self) -> StrategyStatus;

    /// Pause or resume the strategy
    fn set_paused(&mut self, _paused: bool) {}
    /// Close all open positions in this strategy and suppress new entries
    /// until the next non-flat routing decision. Default no-op so strategies
    /// that don't hold inventory compile unchanged.
    fn force_flat(&mut self) {}
    /// Client-order-ids (as the strategy set them, pre-owner-tag) of resting
    /// orders this strategy wants cancelled on the next engine cycle. Default
    /// empty — strategies that don't place resting orders never cancel.
    fn pending_cancels(&mut self) -> Vec<String> { Vec::new() }
    /// Current capital including compounded profits
    fn current_capital(&self) -> f64 { 0.0 }
    /// Initial capital before compounding
    fn initial_capital(&self) -> f64 { 0.0 }
    /// Cumulative realized PnL (closed trades only). Used by the engine to feed
    /// the portfolio circuit breaker on a stable (non-MTM) basis.
    fn realized_pnl(&self) -> f64 { 0.0 }
    /// Real capital currently deployed in this strategy's open positions (cost
    /// basis). Used by the CapitalManager for per-strategy visibility. Default 0.
    fn deployed_capital(&self) -> f64 { 0.0 }
    /// Base-asset quantity this strategy believes it holds in the book (long
    /// inventory). Used by the hourly reconciliation to spot orphaned or
    /// phantom inventory. Default 0 for strategies that hold nothing.
    fn tracked_base_qty(&self) -> f64 { 0.0 }
    /// The engine dropped one of this strategy's orders without a fill: vetoed
    /// before reaching the exchange, rejected by it (e.g. paper "NAKED SELL"),
    /// or cancelled because the circuit breaker tripped. `client_order_id` is
    /// the id the strategy set (owner tag stripped). Strategies that wait for
    /// an order's fill must forget it here, or they wait forever.
    fn on_order_dropped(&mut self, _client_order_id: &str) {}
    /// An open spot LONG this strategy restored from disk, as
    /// `(remaining_qty, entry_price)`. A paper restart reseeds the book (all
    /// USDT), so the engine re-funds this base at boot; otherwise the first
    /// exit is rejected as a naked sell. Default None (nothing persisted).
    fn persisted_long(&self) -> Option<(f64, f64)> { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal Strategy impl for unit-testing default trait behavior. Similar
    /// in shape to the `EchoLimit` mock in `tests/backtest_replay.rs` but
    /// trimmed to just the required methods.
    #[derive(Default)]
    struct NullStrategy;

    #[async_trait]
    impl Strategy for NullStrategy {
        fn name(&self) -> &str { "null" }
        fn trading_pair(&self) -> &str { "TESTUSDT" }

        async fn on_tick(&mut self, _ctx: &TickContext) -> Result<Vec<OrderRequest>> {
            Ok(vec![])
        }
        async fn on_fill(&mut self, _fill: &Fill) -> Result<Vec<OrderRequest>> {
            Ok(vec![])
        }
        async fn on_start(&mut self) -> Result<Vec<OrderRequest>> {
            Ok(vec![])
        }
        async fn on_stop(&mut self) -> Result<()> {
            Ok(())
        }

        fn status(&self) -> StrategyStatus {
            StrategyStatus {
                name: "null".into(),
                pair: "TESTUSDT".into(),
                state: "idle".into(),
                pnl: 0.0,
                open_orders: 0,
                details: String::new(),
            }
        }
    }

    #[test]
    fn test_force_flat_default_is_no_op() {
        let mut s = NullStrategy::default();
        // Default impl must compile without an override and must not panic.
        s.force_flat();
        assert!(true);
    }
}
