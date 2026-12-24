use std::sync::Arc;
use axum::Router;
use axum::routing::{get, post, delete};

use crate::bar_cache::BarCache;
use crate::connector::Connector;
use crate::strategy::status_cache::StrategyStatusCache;
use crate::strategy::regime_cache::RegimeCache;
use crate::strategy::routing_cache::RoutingCache;
use crate::capital::CapitalManager;
use super::order_command::EngineCommandBus;

use super::handlers;

/// Shared application state: an Arc-wrapped Connector accessible by all handlers.
#[derive(Clone)]
pub struct AppState {
    pub connector: Arc<dyn Connector>,
    pub bars: BarCache,
    pub strategies: StrategyStatusCache,
    pub regime_cache: RegimeCache,
    pub routing_cache: RoutingCache,
    pub capital: CapitalManager,
    pub order_commands: EngineCommandBus,
}

impl AppState {
    pub fn new(connector: Arc<dyn Connector>, bars: BarCache, strategies: StrategyStatusCache, regime_cache: RegimeCache, routing_cache: RoutingCache, capital: CapitalManager, order_commands: EngineCommandBus) -> Self {
        Self { connector, bars, strategies, regime_cache, routing_cache, capital, order_commands }
    }
}

/// Build the axum router with all API endpoints.
pub fn create_router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/health", get(handlers::health))
        .route("/api/v1/order", post(handlers::place_order))
        .route("/api/v1/order", delete(handlers::cancel_order))
        .route("/api/v1/orders", delete(handlers::cancel_all_orders))
        .route("/api/v1/balances", get(handlers::get_balances))
        .route("/api/v1/orders", get(handlers::get_open_orders))
        .route("/api/v1/orderbook", get(handlers::get_order_book))
        .route("/api/v1/klines", get(handlers::get_klines))
        .route("/api/v1/strategies", get(handlers::get_strategies))
        .route("/api/v1/regime", post(handlers::update_regime))
        .route("/api/v1/routing", post(handlers::update_routing))
        .route("/api/v1/capital", get(handlers::get_capital))
        .route("/api/v1/promotion_report", get(handlers::get_promotion_report))
        .route("/api/v1/trades", get(handlers::get_trades))
        .route("/api/v1/positions", get(handlers::get_positions))
        .route("/api/v1/book_check", get(handlers::book_check))
        .route("/api/v1/vetoes", get(handlers::recent_vetoes))
        // No CORS layer on purpose: the dashboard uses Vite's same-origin proxy
        // and the sidecars call server-to-server, so nobody needs it. A
        // permissive layer let any web page in the user's browser call
        // DELETE /orders etc. while the SSM tunnel was open.
        .with_state(state)
}
