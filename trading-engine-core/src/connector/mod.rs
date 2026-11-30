pub mod types;
pub mod client_id;
pub mod binance_rest;
pub mod binance_ws;
pub mod gateio_rest;
pub mod gateio_ws;
pub mod paper;
pub mod perp_price;
pub mod price_verify;

use async_trait::async_trait;
use anyhow::Result;
use std::collections::HashMap;
use types::*;

#[async_trait]
pub trait Connector: Send + Sync {
    async fn place_order(&self, req: &OrderRequest) -> Result<OrderResponse>;
    async fn cancel_order(&self, symbol: &str, order_id: &str) -> Result<()>;
    async fn cancel_all_orders(&self, symbol: &str) -> Result<Vec<CancelResult>>;
    async fn get_balances(&self) -> Result<HashMap<String, f64>>;
    async fn get_open_orders(&self, symbol: &str) -> Result<Vec<OpenOrder>>;
    async fn get_order_book(&self, symbol: &str, limit: u16) -> Result<OrderBook>;
    async fn get_klines(&self, symbol: &str, interval: &str, limit: u16) -> Result<Vec<crate::models::bar::Bar>>;

    /// Attempt to fill open paper orders for `symbol` at the given market price.
    /// Only orders matching `symbol` are evaluated — orders for other pairs must
    /// not fill against this price. Default: no-op (real exchanges fill server-side).
    /// Client ids of orders the venue dropped without a fill since the last
    /// call (paper: "NAKED SELL" / "UNFUNDED BUY" rejections at fill time).
    /// The engine forwards them to the owning strategy via `on_order_dropped`.
    async fn take_dropped_orders(&self) -> Vec<String> { Vec::new() }

    /// LIVE venues: poll the tracked orders `(engine_tag, symbol, order_id)` and
    /// return (new fills since the last poll, orders that ended without a full
    /// fill — cancelled/rejected/expired, orders now fully filled). The paper
    /// connector fills via `try_fill_at_price` instead, so the default is empty.
    async fn poll_order_updates(&self, _tracked: &[(String, String, String)])
        -> (Vec<types::Fill>, Vec<String>, Vec<String>) {
        (Vec::new(), Vec::new(), Vec::new())
    }

    async fn try_fill_at_price(&self, _symbol: &str, _market_price: f64) -> Vec<types::Fill> {
        Vec::new()
    }

    /// Paper-mode boot reconciliation: fund a position whose base inventory was
    /// wiped by a paper restart (see `Engine::reconcile_signal_positions`).
    /// `already_reconstructed` is base this boot pass has already funded for
    /// the same coin (another position on it), so the idempotence check counts
    /// it. Returns the quantity actually funded. Default: no-op — live books
    /// persist balances at the exchange and never need reconstruction.
    async fn fund_reconstructed_position(&self, _symbol: &str, _qty: f64, _entry_price: f64, _already_reconstructed: f64) -> Result<f64> {
        Ok(0.0)
    }

    /// Cumulative realized PnL tracked by the paper book (Task 6 invariant
    /// bound). Default None — unavailable on live connectors.
    fn paper_realized_pnl(&self) -> Option<f64> {
        None
    }

    /// Average cost basis (quantity, price) per base asset tracked by the paper
    /// book. Default None — unavailable on live connectors.
    fn paper_cost_basis(&self) -> Option<HashMap<String, (f64, f64)>> {
        None
    }
}
