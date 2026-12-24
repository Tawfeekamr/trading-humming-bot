use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, Duration};
use tracing::{info, warn, error};
use tokio::sync::mpsc;

use crate::config::AppConfig;
use crate::connector::Connector;
use crate::connector::binance_ws::{BinanceWs, WsEvent};
use crate::connector::types::*;
use crate::connector::price_verify::PriceVerifier;
use crate::price_filter::{FilterDecision, VerifyResult, validated_mid};
use crate::risk::RiskManager;
use crate::risk::pre_trade::{self, OrderRateLimiter, PreTradeLimits};
use crate::capital::CapitalManager;
use crate::notifications::TelegramBot;
use crate::strategy::{Strategy, TickContext, MarketRegime};
use crate::strategy::status_cache::StrategyStatusCache;
use crate::strategy::regime_cache::RegimeCache;
use crate::strategy::routing_cache::RoutingCache;
use crate::models::bar::Bar;
use crate::bar_cache::BarCache;
use crate::signal::SignalEngine;
use crate::signal::types::SignalPosition;
use crate::api::order_command::EngineCommand;

async fn recv_api_command(rx: &mut Option<mpsc::Receiver<EngineCommand>>) -> Option<EngineCommand> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

struct PriceVerifyRequest {
    symbol: String,
    book: OrderBook,
    suspect_mid: f64,
    last_good_mid: f64,
    tolerance_pct: f64,
    timeout: Duration,
    verifier: Arc<dyn PriceVerifier>,
    generation: u64,
    filter_mid: f64,
}

struct PriceVerifyCompletion {
    symbol: String,
    book: OrderBook,
    result: VerifyResult,
    generation: u64,
    filter_mid: f64,
}

fn spawn_price_verifier_worker(
    mut requests: mpsc::Receiver<PriceVerifyRequest>,
    results: mpsc::Sender<PriceVerifyCompletion>,
) {
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let result = match tokio::time::timeout(
                request.timeout,
                request.verifier.verify(
                    &request.symbol,
                    request.suspect_mid,
                    request.last_good_mid,
                    request.tolerance_pct,
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => VerifyResult::Unavailable,
            };
            if results
                .send(PriceVerifyCompletion {
                    symbol: request.symbol,
                    book: request.book,
                    result,
                    generation: request.generation,
                    filter_mid: request.filter_mid,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
}
pub struct Engine {
    config: AppConfig,
    connector: Arc<dyn Connector>,
    strategies: Vec<Box<dyn Strategy>>,

    risk: RiskManager,
    telegram: TelegramBot,
    signal: Option<SignalEngine>,
    bar_buffers: BarCache,
    order_books: HashMap<String, OrderBook>,
    price_filter: crate::price_filter::PriceFilter,
    price_verifier: Arc<dyn PriceVerifier>,
    price_verify_tx: mpsc::Sender<PriceVerifyRequest>,
    price_verify_rx: mpsc::Receiver<PriceVerifyCompletion>,
    price_verifying: HashSet<String>,
    status_cache: StrategyStatusCache,
    regime_cache: RegimeCache,
    price_generation: HashMap<String, u64>,
    pending_verification_books: HashMap<String, (OrderBook, f64, u64)>,
    /// at the top of `tick_strategies` to pause non-active engines and force
    /// flat when the router says so. None (or stale) ⇒ route unchanged.
    routing_cache: RoutingCache,
    capital: CapitalManager,
    /// Throttle for risk-state persistence (see feed_breaker). None = save next tick.
    last_risk_save: Option<Instant>,
    /// Whether the peak-equity invariant has logged its healthy first pass —
    /// one positive confirmation per boot, then silence.
    invariant_first_pass_logged: bool,
    /// Last mid seen per base asset (fallback valuation, see feed_breaker).
    last_mids: HashMap<String, f64>,
    /// Rate limit for the "no price for held asset" warning.
    last_unpriced_warn: Option<Instant>,
    /// client_order_id (owner-tagged) → (symbol, exchange order_id) for orders
    /// this engine has placed, so strategies can cancel their own resting orders
    /// (e.g. swing's resting TP1 / hard stop) via `pending_cancels`.
    placed_orders: HashMap<String, (String, String)>,
    api_commands: Option<mpsc::Receiver<EngineCommand>>,
    /// Pre-trade limits and the per-symbol order-rate window (XRP incident hardening).
    pre_trade_limits: PreTradeLimits,
    order_rate: OrderRateLimiter,
    /// Hourly book reconciliation: when it last ran, when free capital first hit
    /// zero, and when each alert key last fired (6 h dedupe).
    boot_at: Instant,
    last_reconcile: Option<Instant>,
    free_zero_since: Option<Instant>,
    alert_last_sent: HashMap<String, Instant>,
    /// Last orders blocked before reaching the exchange (newest last), for /vetoes.
    vetoes: std::collections::VecDeque<serde_json::Value>,
    /// Order ledger file (ORDER_LEDGER_PATH, default data/order_ledger.jsonl).
    ledger_path: std::path::PathBuf,
    /// Live order poller throttle.
    last_live_poll: Option<Instant>,
}

/// How many blocked orders /vetoes remembers.
const VETO_HISTORY: usize = 50;
/// Entries are vetoed when the last order-book update is older than this.
const MAX_BOOK_AGE_MS: i64 = 10_000;
/// Smallest order value the venue accepts (Binance spot NOTIONAL filter).
const MIN_ORDER_NOTIONAL: f64 = 5.0;

impl Engine {
    pub fn new(
        config: AppConfig,
        connector: Arc<dyn Connector>,
        risk: RiskManager,
        telegram: TelegramBot,
        bar_cache: BarCache,
        status_cache: StrategyStatusCache,
        regime_cache: RegimeCache,
        routing_cache: RoutingCache,
        capital: CapitalManager,
    ) -> Self {
        let price_verifier: Arc<dyn PriceVerifier> =
            Arc::new(crate::connector::price_verify::BinancePriceVerifier::new());
        let (verify_request_tx, verify_request_rx) = mpsc::channel(32);
        let (verify_result_tx, verify_result_rx) = mpsc::channel(32);
        spawn_price_verifier_worker(verify_request_rx, verify_result_tx);

        let mut engine = Self {
            config,
            connector,
            strategies: Vec::new(),
            risk,
            telegram: telegram.clone_for_signal(),
            signal: None, // initialized below
            bar_buffers: bar_cache,
            order_books: HashMap::new(),
            price_filter: crate::price_filter::PriceFilter::new(),
            price_verifier,
            price_verify_tx: verify_request_tx,
            price_verify_rx: verify_result_rx,
            price_verifying: HashSet::new(),
            price_generation: HashMap::new(),
            pending_verification_books: HashMap::new(),
            status_cache,
            regime_cache,
            routing_cache,
            capital,
            last_risk_save: None,
            invariant_first_pass_logged: false,
            last_mids: HashMap::new(),
            last_unpriced_warn: None,
            placed_orders: HashMap::new(),
            api_commands: None,
            pre_trade_limits: PreTradeLimits::default(),
            order_rate: OrderRateLimiter::default(),
            boot_at: Instant::now(),
            last_reconcile: None,
            free_zero_since: None,
            alert_last_sent: HashMap::new(),
            vetoes: std::collections::VecDeque::new(),
            ledger_path: std::env::var("ORDER_LEDGER_PATH")
                .unwrap_or_else(|_| "data/order_ledger.jsonl".to_string()).into(),
            last_live_poll: None,
        };
        // Init signal engine after self.config is set
        engine.signal = engine.config.signal.as_ref().filter(|s| s.enabled).and_then(|sc| {
            match SignalEngine::new(sc, Some(telegram.clone_for_signal())) {
                Ok(se) => Some(se),
                Err(e) => {
                    error!("Signal journal could not be opened ({e}); signal engine DISABLED, other engines keep running");
                    None
                }
            }
        });
        engine
    }

    pub fn add_strategy(&mut self, strategy: Box<dyn Strategy>) {
        info!("Added strategy: {} on {}", strategy.name(), strategy.trading_pair());

        self.strategies.push(strategy);
    }

    pub fn set_api_command_receiver(&mut self, rx: mpsc::Receiver<EngineCommand>) {
        self.api_commands = Some(rx);
    }
    #[cfg(test)]
    pub(crate) fn set_price_verifier(&mut self, verifier: Arc<dyn PriceVerifier>) {
        self.price_verifier = verifier;
    }


    /// Run the main trading loop
    pub async fn run(&mut self) -> Result<()> {
        // Market-data source: paper mode defaults to PRODUCTION data; the
        // testnet feed is opt-in via paper.market_data_testnet. exchange.testnet
        // alone only selects the paper-trade connector — it must not decide the
        // data feed (it silently sourced live bars/fills from the flaky testnet).
        let md_testnet = self.config.exchange.testnet && self.config.paper.market_data_testnet;

        // Startup notification
        let engines = format!(
            "Grid/Trend | Signal {}",
            self.config.signal.as_ref()
                .filter(|s| s.enabled)
                .map(|_| "\u{2713}".to_string())
                .unwrap_or_else(|| "\u{2717}".into()),
        );
        // Telegram being down at boot must not stop the engine: with `?` the
        // process exited and Docker restarted it in a loop, reseeding the paper
        // book and rebasing the breaker each time (Dec 2026 audit D9).
        if let Err(e) = self.telegram.send(
            &self.telegram.format_startup_message(
                if md_testnet { "testnet" } else { "production" },
                &self.config.pairs.iter().filter(|(_, pc)| pc.enabled).map(|(s, _)| s.clone()).collect::<Vec<_>>().join(", "),
                &engines,
            )
        ).await {
            warn!("Startup Telegram message failed (continuing): {}", e);
        }

        // Initialize strategies
        let mut all_orders = Vec::new();
        for (i, strategy) in self.strategies.iter_mut().enumerate() {
            match strategy.on_start().await {
                Ok(orders) => all_orders.extend(Self::tag_owner(i, orders)),
                Err(e) => error!("Strategy {} start failed: {}", strategy.name(), e),
            }
        }
        self.submit_orders(all_orders).await?;

        // Connect to WebSocket (multi-pair) — only enabled pairs
        let pairs: Vec<String> = self.config.pairs.iter()
            .filter(|(_, pc)| pc.enabled)
            .map(|(s, _)| s.clone())
            .collect();
        let ws = BinanceWs::new(md_testnet);
        let mut ws_rx = ws.subscribe_multi(&pairs, &self.config.timeframe).await?;

        info!("Engine running — processing events for {} pairs", pairs.len());

        // Preload historical bars so strategies can evaluate state immediately
        // First try loading from persisted file (instant warmup)
        let loaded_from_disk = self.load_bar_buffers().await;
        for pair in &pairs {
            if !loaded_from_disk.contains(pair) {
                let symbol = pair.replace("-", "");
                match self.connector.get_klines(&symbol, &self.config.timeframe, 100).await {
                    Ok(bars) => {
                        // Drop the still-open last bar (partial OHLC).
                        let bars = match crate::bar_cache::interval_ms(&self.config.timeframe) {
                            Some(iv) => crate::bar_cache::closed_only(bars, chrono::Utc::now().timestamp_millis(), iv),
                            None => bars,
                        };
                        let count = bars.len();
                        self.bar_buffers.set(pair.clone(), bars).await;
                        info!("Preloaded {} historical bars for {}", count, pair);
                    }
                    Err(e) => warn!("Failed to preload bars for {}: {}", pair, e),
                }
            } else {
                // Bars cached on disk end where the previous run stopped:
                // fill the downtime gap before replaying them.
                self.backfill_bar_gap(pair, None).await;
            }
        }

        // Replay loaded bars through strategies to restore indicator state
        self.replay_bars_to_strategies().await;

        // Regime cache remains available as a TA fallback, but PPO routing is
        // active only when explicitly configured for live mode. A stale or
        // sentinel routing_cache.json must be inert during shadow evaluation.
        self.regime_cache.load_from_file().await;
        info!("Regime cache loaded from file");

        if self.config.routing.is_live() {
            self.routing_cache.load_from_file().await;
            info!("Routing cache loaded from file (live mode)");
        } else {
            info!("Routing cache ignored (routing mode={})", self.config.routing.mode);
        }

        // Restore placed-orders map so strategies can cancel their own resting
        // orders across restarts (swing TP1 / hard stop placed before shutdown).
        self.load_placed_orders().await;
        self.prune_placed_orders().await;
        info!("Placed orders loaded from file");

        // Restore circuit-breaker state (peak equity, daily baseline, halt) across restarts.
        // Paper/testnet mode reseeds the in-memory book at boot, so a persisted
        // baseline describes a book that no longer exists and is rebased (with a
        // loud log); live mode persists balances, so a latched halt refuses to start.
        let risk_path = std::env::var("RISK_STATE_PATH").unwrap_or_else(|_| "data/risk_state.json".to_string());
        // Paper-mode boot reconciliation runs FIRST so boot equity (and the
        // rebased breaker baseline) accounts for reconstructed positions' cost.
        if self.config.exchange.testnet {
            let mut signal_claims: HashMap<String, f64> = HashMap::new();
            if let Some(signal_engine) = &self.signal {
                let positions = {
                    let mut mgr = signal_engine.position_mgr().await;
                    mgr.reload_state();
                    mgr.get_open_positions().into_iter().cloned().collect::<Vec<_>>()
                };
                let streamed: Vec<String> = self.config.pairs.iter()
                    .filter(|(_, pc)| pc.enabled).map(|(p, _)| p.clone()).collect();
                let positions = Self::streamed_signal_positions(&positions, &streamed);
                signal_claims = Self::reconcile_signal_positions(self.connector.as_ref(), &positions).await;
            }
            // Strategy-held longs (trend saves its position to disk; the paper
            // book does not survive the restart). Without this the first exit
            // after every deploy is rejected as a naked sell (30 Nov 2026, DOGE).
            let held: Vec<(String, f64, f64)> = self.strategies.iter()
                .filter_map(|s| s.persisted_long().map(|(q, e)| (s.trading_pair().to_string(), q, e)))
                .collect();
            Self::reconcile_strategy_longs(self.connector.as_ref(), &held, &signal_claims).await;
        }
        let boot_balances = self.connector.get_balances().await.unwrap_or_default();
        // No order book has arrived yet at boot: value held coins (the re-funded
        // positions) at their cost basis, not 0 — otherwise the start-of-day
        // baseline was understated by their cost (Dec 2026 audit D4).
        let (boot_equity, boot_unpriced) =
            Self::portfolio_equity_valued(&boot_balances, &self.order_books, &self.fallback_prices());
        if !boot_unpriced.is_empty() {
            warn!("Boot equity excludes held {:?}: no price or cost basis yet", boot_unpriced);
        }
        let continuity = if self.config.exchange.testnet {
            crate::risk::BookContinuity::Reseeded
        } else {
            crate::risk::BookContinuity::Persisted
        };
        match crate::risk::load_state(&mut self.risk.circuit_breaker, &risk_path, boot_equity, continuity) {
            Ok(Some(discarded)) => {
                warn!(
                    "REBASED circuit-breaker baseline to boot equity {:.2}: the paper book was reseeded at boot, \
                     discarding persisted peak={:.2} start_of_day={:.2} halted={} (stale baseline from a wiped book \
                     latched the breaker against an unreachable peak)",
                    boot_equity, discarded.peak_equity, discarded.start_of_day_equity, discarded.was_halted
                );
            }
            Ok(None) => {}
            Err(reason) => {
                error!("Circuit breaker refusing to start: {}", reason);
                anyhow::bail!("circuit breaker refused to start: {}", reason);
            }
        }
        info!("Circuit breaker loaded: peak={:.0} sod={:.0} halted={}",
            self.risk.circuit_breaker.peak_equity(),
            self.risk.circuit_breaker.start_of_day_equity(),
            self.risk.circuit_breaker.is_halted_raw());

        // Main event loop. API order/cancel commands are handled here so HTTP
        // callers mutate exchange state through the same Engine-owned path as
        // strategy orders, not directly from axum handler tasks.
        let mut api_commands = self.api_commands.take();
        loop {
            tokio::select! {
                cmd = recv_api_command(&mut api_commands) => {
                    if let Some(cmd) = cmd {
                        self.handle_api_command(cmd).await;
                    } else {
                        api_commands = None;
                    }
                }
                verification = self.price_verify_rx.recv() => {
                    let Some(verification) = verification else { continue; };
                    self.handle_price_verification(verification).await?;
                }
                event = ws_rx.recv() => {
                    let Some(event) = event else { break; };
                    match event {
                        WsEvent::OrderBookUpdate { symbol, bids, asks } => {
                            let pair_key = self.find_pair_for_symbol(&symbol)
                                .unwrap_or_else(|| symbol.clone());
                            let book = OrderBook {
                                symbol: pair_key.clone(),
                                bids,
                                asks,
                                timestamp: chrono::Utc::now().timestamp_millis(),
                            };
                            let cfg_pi = &self.config.price_integrity;
                            let mut should_insert = !cfg_pi.enabled;
                            if cfg_pi.enabled {
                                match self.price_filter.observe(&pair_key, &book, cfg_pi) {
                                    FilterDecision::Accept => {
                                        should_insert = true;
                                        self.pending_verification_books.remove(&pair_key);
                                    }
                                    FilterDecision::HardReject => {
                                        self.pending_verification_books.remove(&pair_key);
                                        warn!("Price filter: hard-reject {}; holding last-good", pair_key);
                                    }
                                    FilterDecision::HoldSuspect => {
                                        if let Some(mid) = validated_mid(&book) {
                                            self.remember_pending_verification(&pair_key, book.clone(), mid);
                                        }
                                    }
                                    FilterDecision::SuspectNewVerify => {
                                        let Some(suspect_mid) = validated_mid(&book) else {
                                            warn!("Price filter: invalid suspect book {}; holding last-good", pair_key);
                                            continue;
                                        };
                                        let generation = self.remember_pending_verification(
                                            &pair_key,
                                            book.clone(),
                                            suspect_mid,
                                        );
                                        self.enqueue_price_verification(
                                            &pair_key,
                                            book.clone(),
                                            suspect_mid,
                                            generation,
                                            suspect_mid,
                                        );
                                    }
                                }
                            }
                            if should_insert {
                                self.order_books.insert(pair_key.clone(), book);
                            }
                            self.tick_strategies().await?;
                            self.process_paper_fills().await?;
                            self.poll_live_orders().await?;
                            self.feed_breaker().await;
                        }
                        WsEvent::Kline { symbol, bar, is_closed } => {
                            if is_closed {
                                let pair_key = self.find_pair_for_symbol(&symbol)
                                    .unwrap_or(symbol);
                                // A WS reset across a bar close skips bars; fill
                                // the gap from REST before appending this one.
                                self.backfill_bar_gap(&pair_key, Some(bar.timestamp)).await;
                                self.bar_buffers.push_closed_bar(pair_key, bar).await;
                                self.save_bar_buffers().await;
                            }
                        }
                        WsEvent::Trade { symbol, price, .. } => {
                            let _ = (symbol, price);
                        }
                        _ => {}
                    }

                    if let Some(signal) = &self.signal {
                        signal.manage_positions(&*self.connector).await;
                    }
                }
            }
        }
        self.api_commands = api_commands;

        warn!("WebSocket event stream ended");
        Ok(())
    }

    fn remember_pending_verification(
        &mut self,
        symbol: &str,
        book: OrderBook,
        suspect_mid: f64,
    ) -> u64 {
        let generation = self
            .price_generation
            .entry(symbol.to_string())
            .and_modify(|generation| *generation = generation.saturating_add(1))
            .or_insert(0);
        let generation = *generation;
        self.pending_verification_books
            .insert(symbol.to_string(), (book, suspect_mid, generation));
        generation
    }

    fn enqueue_price_verification(
        &mut self,
        symbol: &str,
        book: OrderBook,
        suspect_mid: f64,
        generation: u64,
        filter_mid: f64,
    ) {
        if !self.price_verifying.insert(symbol.to_string()) {
            return;
        }
        let cfg_pi = &self.config.price_integrity;
        let last_good_mid = self
            .price_filter
            .last_good(symbol)
            .unwrap_or(suspect_mid);
        let request = PriceVerifyRequest {
            symbol: symbol.to_string(),
            book,
            suspect_mid,
            last_good_mid,
            tolerance_pct: cfg_pi.verify_tolerance_pct,
            timeout: Duration::from_millis(cfg_pi.verify_timeout_ms),
            verifier: self.price_verifier.clone(),
            generation,
            filter_mid,
        };
        if self.price_verify_tx.try_send(request).is_err() {
            self.price_verifying.remove(symbol);
            self.pending_verification_books.remove(symbol);
            self.price_filter.resolve_verify(
                symbol,
                &VerifyResult::Unavailable,
                suspect_mid,
                cfg_pi,
            );
            warn!("Price verifier unavailable for {}; holding last-good", symbol);
        }
    }

    async fn handle_price_verification(&mut self, completion: PriceVerifyCompletion) -> Result<()> {
        if !self.price_verifying.remove(&completion.symbol) {
            return Ok(());
        }

        let cfg_pi = &self.config.price_integrity;
        let was_suspect = self.price_filter.is_suspect(&completion.symbol);
        self.price_filter.resolve_verify(
            &completion.symbol,
            &completion.result,
            completion.filter_mid,
            cfg_pi,
        );

        let pending = self
            .pending_verification_books
            .remove(&completion.symbol);
        let mut accepted_book = None;
        if let Some((latest_book, latest_mid, latest_generation)) = pending {
            if latest_generation == completion.generation {
                if completion.result == VerifyResult::Confirmed
                    && was_suspect
                    && !self.price_filter.is_suspect(&completion.symbol)
                {
                    accepted_book = Some(latest_book);
                } else if self.price_filter.is_suspect(&completion.symbol) {
                    self.pending_verification_books.insert(
                        completion.symbol.clone(),
                        (latest_book, latest_mid, latest_generation),
                    );
                }
            } else {
                match self
                    .price_filter
                    .observe(&completion.symbol, &latest_book, cfg_pi)
                {
                    FilterDecision::Accept => accepted_book = Some(latest_book),
                    FilterDecision::SuspectNewVerify => {
                        self.pending_verification_books.insert(
                            completion.symbol.clone(),
                            (latest_book.clone(), latest_mid, latest_generation),
                        );
                        self.enqueue_price_verification(
                            &completion.symbol,
                            latest_book,
                            latest_mid,
                            latest_generation,
                            if completion.result == VerifyResult::Confirmed {
                                latest_mid
                            } else {
                                completion.filter_mid
                            },
                        );
                    }
                    FilterDecision::HoldSuspect => {
                        self.pending_verification_books.insert(
                            completion.symbol.clone(),
                            (latest_book.clone(), latest_mid, latest_generation),
                        );
                        self.enqueue_price_verification(
                            &completion.symbol,
                            latest_book,
                            latest_mid,
                            latest_generation,
                            completion.filter_mid,
                        );
                    }
                    FilterDecision::HardReject => {}
                }
            }
        } else if completion.result == VerifyResult::Confirmed
            && was_suspect
            && !self.price_filter.is_suspect(&completion.symbol)
        {
            accepted_book = Some(completion.book);
        }

        if let Some(book) = accepted_book {
            self.order_books.insert(completion.symbol.clone(), book);
            self.tick_strategies().await?;
            self.process_paper_fills().await?;
            self.feed_breaker().await;
        } else if completion.result != VerifyResult::Confirmed {
            warn!(
                "Price filter: {} verification {:?}; holding last-good",
                completion.symbol, completion.result
            );
        }
        Ok(())
    }

    async fn handle_api_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::PlaceOrder { req, respond_to } => {
                let result = self.place_api_order(req).await.map_err(|e| e.to_string());
                let _ = respond_to.send(result);
            }
            EngineCommand::CancelOrder { symbol, order_id, respond_to } => {
                let result = self.cancel_api_order(&symbol, &order_id).await.map_err(|e| e.to_string());
                let _ = respond_to.send(result);
            }
            EngineCommand::CancelAllOrders { symbol, respond_to } => {
                let result = self.cancel_all_api_orders(&symbol).await.map_err(|e| e.to_string());
                let _ = respond_to.send(result);
            }
            EngineCommand::BookCheck { respond_to } => {
                let _ = respond_to.send(Ok(self.book_check_now().await));
            }
            EngineCommand::RecentVetoes { respond_to } => {
                let list: Vec<serde_json::Value> = self.vetoes.iter().rev().cloned().collect();
                let _ = respond_to.send(Ok(serde_json::json!({ "count": list.len(), "vetoes": list })));
            }
        }
    }

    async fn place_api_order(&mut self, mut req: OrderRequest) -> Result<OrderResponse> {
        if let Err(reason) = self.normalize_order(&mut req) {
            self.record_veto(&req, None, &reason);
            anyhow::bail!("order blocked: {}", reason);
        }
        if !req.reduce_only {
            if self.is_price_suspect(&req.symbol) {
                self.record_veto(&req, None, "price suspect");
                anyhow::bail!("order blocked: price suspect");
            }
            if let Err(e) = self.risk.check_trading_allowed() {
                self.record_veto(&req, None, &format!("trading halted: {}", e));
                return Err(e);
            }
        }
        if let Err(reason) = self.pre_trade_check(&req, None).await {
            self.record_veto(&req, None, &reason);
            anyhow::bail!("order blocked: {}", reason);
        }

        let resp = self.connector.place_order(&req).await?;
        info!("API order placed through Engine: {} {} {} @ {}",
            resp.order_id, resp.symbol, resp.quantity, resp.price);
        self.ledger(serde_json::json!({"event": "placed", "source": "api", "client_order_id": resp.client_order_id,
            "order_id": resp.order_id, "symbol": resp.symbol, "side": format!("{:?}", req.side),
            "type": format!("{:?}", req.order_type), "price": req.price, "quantity": req.quantity,
            "reduce_only": req.reduce_only}));
        if let Some(cid) = &resp.client_order_id {
            self.placed_orders.insert(
                cid.clone(),
                (resp.symbol.clone(), resp.order_id.clone()),
            );
            self.save_placed_orders().await;
        }
        Ok(resp)
    }
    async fn cancel_api_order(&mut self, symbol: &str, order_id: &str) -> Result<()> {
        self.connector.cancel_order(symbol, order_id).await?;
        let original_len = self.placed_orders.len();
        self.placed_orders.retain(|_, (mapped_symbol, mapped_order_id)| {
            mapped_symbol != symbol || mapped_order_id != order_id
        });
        if self.placed_orders.len() != original_len {
            self.save_placed_orders().await;
        }
        Ok(())
    }

    async fn cancel_all_api_orders(&mut self, symbol: &str) -> Result<Vec<CancelResult>> {
        let results = self.connector.cancel_all_orders(symbol).await?;
        let original_len = self.placed_orders.len();
        self.placed_orders.retain(|_, (mapped_symbol, _)| mapped_symbol != symbol);
        if self.placed_orders.len() != original_len {
            self.save_placed_orders().await;
        }
        Ok(results)
    }
    async fn tick_strategies(&mut self) -> Result<()> {
        self.capital.reset_tick_grants(); // fresh per-tick allocation budget

        // Shadow mode must never consume active routing state, including a
        // cache left by an earlier live run. Only explicit live mode reads it.
        let routing_entry = if self.config.routing.is_live() {
            self.routing_cache.get().await
        } else {
            None
        };
        if let Some(r) = routing_entry.as_ref() {
            // strategy (or it's an explicit GO_FLAT). An unknown name — e.g.
            // "swing" after its strategy was removed while the on-disk PPO
            // policy can still emit swing actions — would match no strategy,
            // pause every engine, and freeze the whole fleet. Ignore unknown
            // names so strategies keep running under their own regime/capital
            // gates, exactly as if no routing decision had been pushed.
            let engine_known = r.flat
                || self.strategies.iter().any(|s| s.name() == r.active_engine);
            if engine_known {
                for s in self.strategies.iter_mut() {
                    let is_active = s.name() == r.active_engine;
                    s.set_paused(!is_active);
                    if r.flat {
                        s.force_flat();
                    }
                }
                // PPO size signal: scale the active engine's capital grant ceiling
                // (0.5 / 1.0 / 1.5). Defense-in-depth (I2): clear every OTHER
                // engine's mult to 0.0 first so a paused engine whose on_tick still
                // runs (e.g. managing exits) can't draw capital it shouldn't have.
                for s in self.strategies.iter() {
                    if s.name() != r.active_engine {
                        self.capital.set_size_mult(s.name(), 0.0);
                    }
                }
                self.capital.set_size_mult(&r.active_engine, r.size_mult);
            } else {
                let known: Vec<&str> =
                    self.strategies.iter().map(|s| s.name()).collect();
                warn!(
                    "Routing active_engine='{}' matches no instantiated strategy \
                     (known: {:?}); ignoring to avoid freezing the fleet",
                    r.active_engine, known
                );
            }
        }

        let mut all_orders = Vec::new();
        let mut all_cancels: Vec<(usize, String)> = Vec::new();
        for (i, strategy) in self.strategies.iter_mut().enumerate() {
            let pair = strategy.trading_pair().to_string();
            let order_book = self.order_books.get(&pair).cloned().unwrap_or(OrderBook {
                symbol: pair.clone(),
                bids: Vec::new(),
                asks: Vec::new(),
                timestamp: 0,
            });

            let balances = self.connector.get_balances().await.unwrap_or_default();
            let decision_timestamp = chrono::Utc::now().timestamp_millis();
            let regime_entry = self.regime_cache.get_entry(&pair).await;
            let (regime, regime_confidence, regime_model_version, regime_artifact_sha256,
                regime_feature_contract_hash, regime_age_ms) = regime_entry
                .map(|entry| {
                    let regime = match entry.regime {
                        0 => MarketRegime::Ranging,
                        1 => MarketRegime::Trending,
                        _ => MarketRegime::Danger,
                    };
                    let age_ms = (decision_timestamp - entry.timestamp).max(0);
                    (
                        Some(regime),
                        entry.confidence,
                        entry.model_version,
                        entry.artifact_sha256,
                        entry.feature_contract_hash,
                        Some(age_ms),
                    )
                })
                .unwrap_or((None, 0.0, None, None, None, None));

            let ctx = TickContext {
                order_book,
                recent_bars: self.bar_buffers.get(&pair, 1500).await,
                balances,
                open_orders: Vec::new(),
                regime,
                regime_confidence,
                regime_model_version,
                regime_artifact_sha256,
                regime_feature_contract_hash,
                regime_age_ms,
                router_mode: routing_entry.as_ref().map(|_| "active".to_string()),
                router_action: routing_entry.as_ref().map(|r| if r.flat { "flat" } else { "route" }.to_string()),
                router_engine: routing_entry.as_ref().map(|r| r.active_engine.clone()),
                router_size_mult: routing_entry.as_ref().map(|r| r.size_mult),
                timestamp: decision_timestamp,
                capital: Some(self.capital.clone()),
                replay: false,
            };

            match strategy.on_tick(&ctx).await {
                Ok(orders) => all_orders.extend(Self::tag_owner(i, orders)),
                Err(e) => warn!("Strategy {} tick error: {}", strategy.name(), e),
            }
            for cid in strategy.pending_cancels() {
                all_cancels.push((i, cid));
            }
        }
        self.submit_orders(all_orders).await?;
        // Process cancels AFTER placing new orders, so a stop replacement keeps a
        // protective order live at all times (place runner stop, then cancel old).
        self.process_cancels(all_cancels).await;

        // Update shared status cache for API access
        let statuses: Vec<_> = self.strategies.iter().map(|s| s.status()).collect();
        self.status_cache.update(statuses).await;

        Ok(())
    }

    /// Tag each order with the owning strategy index (encoded in client_order_id)
    /// so a paper fill can be routed back to the strategy that placed the order.
    /// Any client_order_id the strategy already set is preserved after the tag.
    fn tag_owner(idx: usize, mut orders: Vec<OrderRequest>) -> Vec<OrderRequest> {
        for o in &mut orders {
            let existing = o.client_order_id.take().unwrap_or_default();
            o.client_order_id = Some(format!("owner:{}#{}", idx, existing));
        }
        orders
    }

    /// Recover the owning strategy index from a fill's client_order_id.
    fn owner_index(fill: &Fill) -> Option<usize> {
        let cid = fill.client_order_id.as_deref()?;
        let rest = cid.strip_prefix("owner:")?;
        rest.split('#').next()?.parse().ok()
    }

    /// Mark-to-market portfolio equity: USDT balance + Σ (base × mid) across
    /// order books. A grid buy (cash → inventory at the same price) is net-zero
    /// here, so it doesn't falsely look like a drawdown the way realized-PnL
    /// (cash-flow) accounting would.
    pub fn portfolio_equity_mtm(
        balances: &HashMap<String, f64>,
        order_books: &HashMap<String, OrderBook>,
    ) -> f64 {
        let mut equity = balances.get("USDT").copied().unwrap_or(0.0);
        for (pair, ob) in order_books {
            if let Some(mid) = ob.mid_price() {
                let base = pair.split('-').next().unwrap_or("");
                if !base.is_empty() {
                    equity += balances.get(base).copied().unwrap_or(0.0) * mid;
                }
            }
        }
        equity
    }

    /// Mark-to-market equity with a fallback price per held asset: the order
    /// book mid when there is one, else `fallback[asset]` (last known mid, or
    /// the paper cost basis). Returns (equity, held assets with no price at
    /// all). Used so one coin without a book (e.g. a re-funded position before
    /// its first tick) no longer blinds the breaker and capital accounting
    /// (Dec 2026 audit D1/D4): it is valued at its last known price/cost.
    pub fn portfolio_equity_valued(
        balances: &HashMap<String, f64>,
        order_books: &HashMap<String, OrderBook>,
        fallback: &HashMap<String, f64>,
    ) -> (f64, Vec<String>) {
        let mut equity = balances.get("USDT").copied().unwrap_or(0.0);
        let mut unpriced = Vec::new();
        let mut assets: Vec<(&String, &f64)> = balances.iter().collect();
        assets.sort_by(|a, b| a.0.cmp(b.0));
        for (asset, qty) in assets {
            if asset == "USDT" || qty.abs() <= 1e-12 {
                continue;
            }
            let mid = order_books.iter()
                .filter(|(k, _)| pre_trade::base_asset(k) == *asset)
                .find_map(|(_, ob)| ob.mid_price());
            match mid.or_else(|| fallback.get(asset).copied().filter(|p| *p > 0.0)) {
                Some(price) => equity += qty * price,
                None => unpriced.push(asset.clone()),
            }
        }
        (equity, unpriced)
    }

    /// Fallback prices for held assets without a live book: the last mid seen
    /// for the asset, else its paper cost basis (entry cost of re-funded
    /// positions).
    fn fallback_prices(&self) -> HashMap<String, f64> {
        let mut out: HashMap<String, f64> = self.connector.paper_cost_basis()
            .map(|b| b.into_iter().map(|(a, (_, p))| (a, p)).collect())
            .unwrap_or_default();
        for (asset, mid) in &self.last_mids {
            out.insert(asset.clone(), *mid);
        }
        out
    }

    /// Signal positions the paper book may fund at boot: only coins this
    /// engine streams. Others are simulated by the Python listener; funding
    /// them put a coin with no order book into the Rust book, which blinded
    /// the breaker and capital accounting forever (Dec 2026 audit D1).
    pub fn streamed_signal_positions(positions: &[SignalPosition], streamed: &[String]) -> Vec<SignalPosition> {
        positions.iter().filter(|p| streamed.iter().any(|s| s == &p.symbol)).cloned().collect()
    }

    /// Boot reconciliation for a reseeded paper book (root cause C, Oct 2026):
    /// signal_positions.json persists across restarts but paper balances do
    /// not — a restart wiped the base a spot signal long had bought while its
    /// exits kept crediting USDT. Reconstruct each open spot long into the
    /// book: credit `remaining` base AND debit `remaining × entry_price` cash.
    /// Both halves of the original BUY are restored, so this cannot create
    /// USDT from nothing — at entry-price marks, equity is unchanged. Skips
    /// shorts (not backed by base inventory), closed positions, and any
    /// position whose cost exceeds available cash (funding it would mint
    /// value; the naked-sell clamp still bounds its exits).
    pub async fn reconcile_signal_positions(connector: &dyn Connector, positions: &[SignalPosition]) -> HashMap<String, f64> {
        // Base funded per coin, so trend's pass does not count these coins as its own.
        let mut funded_by_signals: HashMap<String, f64> = HashMap::new();
        for pos in positions {
            if pos.is_closed || pos.side != "long" {
                continue;
            }
            let remaining = pos.remaining_amount();
            if remaining <= 1e-12 {
                continue;
            }
            match connector.fund_reconstructed_position(&pos.symbol, remaining, pos.entry_price, 0.0).await {
                Ok(funded) if funded > 0.0 => {
                    *funded_by_signals.entry(pre_trade::base_asset(&pos.symbol)).or_insert(0.0) += funded;
                    info!(
                        "Reconstructed signal position {} into reseeded paper book: +{:.8} base, -${:.2} cash (entry {:.4}, remaining of {:.8})",
                        pos.symbol, funded, funded * pos.entry_price, pos.entry_price, pos.amount
                    );
                }
                Ok(_) => {} // already funded or skipped — logged by the connector
                Err(e) => {
                    warn!("Signal position {} reconstruction failed: {}", pos.symbol, e);
                }
            }
        }
        funded_by_signals
    }

    /// Boot reconciliation for strategy-held spot longs (e.g. trend) in a
    /// reseeded paper book. Same rule as signal positions: credit base AND
    /// debit `qty × entry` cash, so equity at entry marks is unchanged. Runs
    /// after signal reconciliation; base already in the book for a coin is
    /// treated as covering the position (never mints extra coins).
    pub async fn reconcile_strategy_longs(
        connector: &dyn Connector,
        longs: &[(String, f64, f64)],
        claimed_by_others: &HashMap<String, f64>,
    ) {
        // Base already claimed per coin: what signal positions were funded with
        // this boot, plus what THIS pass funds. Those coins belong to their
        // owners; only other base in the book (e.g. seeded) covers a strategy
        // position. Treating a signal's coins as trend's left trend unfunded
        // and its exit a naked sell (Dec 2026 audit D8).
        let mut funded_so_far: HashMap<String, f64> = claimed_by_others.clone();
        for (pair, qty, entry) in longs {
            if *qty <= 1e-12 || *entry <= 0.0 {
                continue;
            }
            let base = pre_trade::base_asset(pair);
            let before = *funded_so_far.entry(base.clone()).or_insert(0.0);
            match connector.fund_reconstructed_position(pair, *qty, *entry, before).await {
                Ok(f) if f > 0.0 => {
                    *funded_so_far.get_mut(&base).unwrap() += f;
                    info!(
                        "Reconstructed strategy long {} into reseeded paper book: +{:.8} base, -${:.2} cash (entry {:.6})",
                        pair, f, f * entry, entry
                    );
                }
                Ok(_) => {}
                Err(e) => warn!("Strategy long {} reconstruction failed: {}", pair, e),
            }
        }
    }

    /// Feed mark-to-market portfolio equity to the circuit breaker + persist.
    async fn feed_breaker(&mut self) {
        // A failed balance read must not be valued as an empty (zero-equity)
        // account: that trips the breaker, and live mode then refuses to start.
        let balances = match self.connector.get_balances().await {
            Ok(b) => b,
            Err(e) => {
                warn!("Breaker skipped this tick: balances unavailable ({})", e);
                return;
            }
        };
        // Remember the latest mid per asset: the fallback when a book goes away.
        for (pair, ob) in &self.order_books {
            if let Some(mid) = ob.mid_price() {
                self.last_mids.insert(pre_trade::base_asset(pair), mid);
            }
        }
        // A held coin without a book is valued at its last mid / cost basis.
        // Only a coin with NO known price at all would be valued at 0 and look
        // like a drawdown; then this tick is skipped — visibly (rate-limited
        // WARN). It used to be a silent debug log, and a signal coin the engine
        // never streams blinded the breaker forever (Dec 2026 audit D1).
        let (equity, unpriced) =
            Self::portfolio_equity_valued(&balances, &self.order_books, &self.fallback_prices());
        if !unpriced.is_empty() {
            let due = self.last_unpriced_warn.map_or(true, |t| t.elapsed() >= Duration::from_secs(600));
            if due {
                warn!("Breaker/capital skipped: no price or cost basis for held {:?}", unpriced);
                self.last_unpriced_warn = Some(Instant::now());
            }
            return;
        }
        let usdt = balances.get("USDT").copied().unwrap_or(0.0);
        // Capital accounting: equity + USDT + real per-strategy deployed capital.
        self.capital.sync_equity(equity, usdt);
        let mut deployed = std::collections::BTreeMap::new();
        for s in self.strategies.iter() {
            *deployed.entry(s.name().to_string()).or_insert(0.0) += s.deployed_capital();
        }
        self.capital.set_deployed(deployed);
        self.maybe_reconcile(&balances, equity).await;
        let was_halted = self.risk.circuit_breaker.is_halted_raw();
        // Peak-equity invariant (Task 6): the breaker's peak can never
        // legitimately exceed initial capital + realized + unrealised PnL by
        // more than 1%. A violation NEVER trips the breaker — it freezes peak
        // updates and alerts. Checked BEFORE record_equity so a phantom spike
        // cannot ratchet the peak past the bound first. Paper mode only: live
        // books hold balances at the exchange and the engine cannot track
        // realized PnL there.
        if self.config.exchange.testnet {
            if let (Some(realized), Some(basis)) =
                (self.connector.paper_realized_pnl(), self.connector.paper_cost_basis())
            {
                let mut unrealised = 0.0;
                for (pair, ob) in &self.order_books {
                    if let Some(mid) = ob.mid_price() {
                        let base = pair.split('-').next().unwrap_or("");
                        let held = balances.get(base).copied().unwrap_or(0.0);
                        if held > 0.0 && !base.is_empty() {
                            let entry = basis.get(base).map(|(_, p)| *p).unwrap_or(0.0);
                            unrealised += (mid - entry) * held;
                        }
                    }
                }
                let already_frozen = self.risk.circuit_breaker.is_peak_frozen();
                if let Some((peak, bound)) = self.risk.check_equity_invariant(
                    self.config.capital.account_usdt,
                    realized,
                    unrealised,
                ) {
                    if !already_frozen {
                        error!(
                            "RISK INVARIANT ALERT: breaker peak {:.2} exceeds the legitimate maximum {:.2} \
                             (highest of initial / initial + realized + unrealised seen, ×1.01; now: initial {:.2} + realized {:.2} + unrealised {:.2}). Peak updates FROZEN \
                             pending review; the breaker was NOT tripped and trading continues.",
                            peak, bound, self.config.capital.account_usdt, realized, unrealised
                        );
                        let _ = self.telegram.send(&format!(
                            "⚠️ RISK INVARIANT: breaker peak ${:.2} exceeds legitimate max ${:.2} \
                             (initial+realized+unrealised ×1.01). Peak frozen for review — trading NOT halted.",
                            peak, bound
                        )).await;
                    }
                } else if !self.invariant_first_pass_logged {
                    // One positive confirmation per boot so a silent invariant
                    // is distinguishable from a skipped one.
                    let bound = self.risk.legit_bound(
                        self.config.capital.account_usdt,
                        realized,
                        unrealised,
                    );
                    info!(
                        "Peak-equity invariant OK: peak {:.2} ≤ legitimate maximum {:.2} \
                         (initial {:.2} + realized {:.2} + unrealised {:.2}, ×1.01)",
                        self.risk.circuit_breaker.peak_equity(), bound,
                        self.config.capital.account_usdt, realized, unrealised
                    );
                    self.invariant_first_pass_logged = true;
                }
            }
        }
        // Daily reset at UTC midnight — BEFORE the drawdown/daily checks, so a
        // still-breached drawdown re-latches in this same call. (It used to run
        // after them, leaving the halt cleared until the next feed_breaker, i.e.
        // one tick in which strategies could open positions during a halt.)
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        if self.risk.circuit_breaker.last_reset_date() != today {
            self.risk.circuit_breaker.set_start_of_day_equity(equity);
            self.risk.circuit_breaker.set_last_reset_date(today);
            // Release a latched halt at the UTC-midnight rollover so trading
            // resumes against a fresh start-of-day baseline. A daily-loss trip
            // clears cleanly (start-of-day was just rebased to current equity);
            // a max-drawdown trip that is still in effect re-latches on the very
            // next check() tick below, so drawdown protection is not weakened.
            self.risk.circuit_breaker.clear_halt();
        }
        self.risk.record_equity(equity);
        let now_halted = self.risk.circuit_breaker.is_halted_raw();
        if now_halted && !was_halted {
            self.cancel_entries_on_halt().await;
        }
        // Persist risk state at most every 5s, or immediately when the halt flag
        // changes. feed_breaker runs on every orderbook update (dozens/sec across
        // pairs); writing risk_state.json (fs::write + rename) on every tick starves
        // the Tokio worker with synchronous disk I/O. (#5 of the concurrency audit.)
        let path = std::env::var("RISK_STATE_PATH").unwrap_or_else(|_| "data/risk_state.json".to_string());
        let now = Instant::now();
        let halt_changed = was_halted != self.risk.circuit_breaker.is_halted_raw();
        let due = self.last_risk_save.map_or(true, |t| now.duration_since(t) >= Duration::from_secs(5));
        if halt_changed || due {
            crate::risk::save_state(&self.risk.circuit_breaker, &path);
            self.last_risk_save = Some(now);
        }
    }

    fn is_price_suspect(&self, symbol: &str) -> bool {
        let pair_key = self
            .find_pair_for_symbol(symbol)
            .unwrap_or_else(|| symbol.to_string());
        self.price_filter.is_suspect(&pair_key)
    }

    async fn submit_orders(&mut self, orders: Vec<OrderRequest>) -> Result<()> {
        let mut placed_any = false;
        for mut req in orders {
            if let Err(reason) = self.normalize_order(&mut req) {
                warn!("Order vetoed (exchange rules): {} {:?} {} — {}", req.symbol, req.side, req.quantity, reason);
                let owner = req.client_order_id.as_deref().and_then(Self::owner_of_cid);
                self.record_veto(&req, owner, &reason);
                if let Some(c) = req.client_order_id.clone() { self.notify_dropped(&c, &format!("vetoed: {}", reason)); }
                continue;
            }
            // Reduce-only orders (exits) bypass the halt check so a circuit
            // breaker trip can't trap open positions.
            if !req.reduce_only {
                if self.is_price_suspect(&req.symbol) {
                    let pair_key = self
                        .find_pair_for_symbol(&req.symbol)
                        .unwrap_or_else(|| req.symbol.clone());
                    warn!(
                        "Order vetoed (price suspect): {} — holding until price verified",
                        pair_key
                    );
                    let owner = req.client_order_id.as_deref().and_then(Self::owner_of_cid);
                    self.record_veto(&req, owner, "price suspect");
                    if let Some(c) = req.client_order_id.clone() { self.notify_dropped(&c, "vetoed: price suspect"); }
                    continue;
                }
                if let Err(e) = self.risk.check_trading_allowed() {
                    warn!("Order vetoed by risk manager (halted): {}", e);
                    let owner = req.client_order_id.as_deref().and_then(Self::owner_of_cid);
                    self.record_veto(&req, owner, &format!("trading halted: {}", e));
                    if let Some(c) = req.client_order_id.clone() { self.notify_dropped(&c, "vetoed: trading halted"); }
                    continue;
                }
            }
            let owner = req.client_order_id.as_deref().and_then(Self::owner_of_cid);
            if let Err(reason) = self.pre_trade_check(&req, owner).await {
                warn!("Order vetoed (pre-trade): {} {:?} {} — {}", req.symbol, req.side, req.quantity, reason);
                self.record_veto(&req, owner, &reason);
                if let Some(c) = req.client_order_id.clone() { self.notify_dropped(&c, &format!("vetoed: {}", reason)); }
                continue;
            }

            match self.connector.place_order(&req).await {
                Ok(resp) => {
                    info!("Order placed: {} {} {} @ {}",
                        resp.order_id, resp.symbol, resp.quantity, resp.price);
                    // Track so the owning strategy can cancel it later by client-id.
                    if let Some(cid) = &resp.client_order_id {
                        self.placed_orders.insert(
                            cid.clone(),
                            (resp.symbol.clone(), resp.order_id.clone()),
                        );
                        placed_any = true;
                    }
                    self.ledger(serde_json::json!({"event": "placed", "client_order_id": resp.client_order_id,
                        "order_id": resp.order_id, "symbol": resp.symbol, "side": format!("{:?}", req.side),
                        "type": format!("{:?}", req.order_type), "price": req.price, "quantity": req.quantity,
                        "reduce_only": req.reduce_only}));
                }
                Err(e) => {
                    error!("Order failed: {}", e);
                    if let Some(c) = req.client_order_id.clone() {
                        self.notify_dropped(&c, &format!("place_failed: {}", e));
                    }
                }
            }
        }
        // One write per batch (was one per order: 144 writes in the XRP burst).
        if placed_any {
            self.save_placed_orders().await;
        }
        Ok(())
    }

    /// Append one order-lifecycle event to the order ledger (JSONL): placed,
    /// vetoed, place_failed, dropped, cancelled, filled. The trade journal only
    /// holds completed round trips; this keeps every order and fill so history
    /// can be reconstructed. Path: ORDER_LEDGER_PATH or data/order_ledger.jsonl.
    fn ledger(&self, mut event: serde_json::Value) {
        use std::io::Write;
        event["ts_ms"] = serde_json::json!(chrono::Utc::now().timestamp_millis());
        let path = &self.ledger_path;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::OpenOptions::new().create(true).append(true).open(path) {
            Ok(mut f) => { let _ = writeln!(f, "{}", event); }
            Err(e) => warn!("Order ledger write failed ({}): {}", path.display(), e),
        }
    }

    /// An order left the book without a fill: forget it and tell its strategy
    /// (otherwise e.g. the grid waits for it forever).
    fn notify_dropped(&mut self, tagged_cid: &str, reason: &str) {
        self.placed_orders.remove(tagged_cid);
        if let Some(idx) = Self::owner_of_cid(tagged_cid) {
            let own = tagged_cid.split_once('#').map(|(_, r)| r).unwrap_or("");
            if let Some(s) = self.strategies.get_mut(idx) {
                s.on_order_dropped(own);
            }
        }
        self.ledger(serde_json::json!({"event": "dropped", "client_order_id": tagged_cid, "reason": reason}));
    }

    /// Breaker just tripped: cancel resting BUY orders (on spot, buys are
    /// entries; sells close positions and stay). Without this, grid buys placed
    /// before the trip kept filling after it.
    async fn cancel_entries_on_halt(&mut self) {
        let symbols: Vec<String> = self.order_books.keys().cloned().collect();
        let mut cancelled = 0;
        for sym in symbols {
            for o in self.connector.get_open_orders(&sym).await.unwrap_or_default() {
                if o.side != crate::models::order::OrderSide::Buy {
                    continue;
                }
                if self.connector.cancel_order(&o.symbol, &o.order_id).await.is_ok() {
                    cancelled += 1;
                    let tagged = self.placed_orders.iter()
                        .find(|(_, (_, oid))| *oid == o.order_id)
                        .map(|(c, _)| c.clone());
                    match tagged {
                        Some(c) => self.notify_dropped(&c, "cancelled: circuit breaker halt"),
                        None => self.ledger(serde_json::json!({"event": "cancelled", "order_id": o.order_id,
                                                               "reason": "circuit breaker halt"})),
                    }
                }
            }
        }
        if cancelled > 0 {
            warn!("Circuit breaker tripped: cancelled {} resting buy orders", cancelled);
            self.save_placed_orders().await;
        }
    }

    /// Owner strategy index from an engine-tagged client id ("owner:2#…").
    fn owner_of_cid(cid: &str) -> Option<usize> {
        cid.strip_prefix("owner:")?.split('#').next()?.parse().ok()
    }

    /// Milliseconds since the last order-book update for a symbol (None if no book).
    fn book_age_ms(&self, symbol: &str) -> Option<i64> {
        let want = pre_trade::norm_symbol(symbol);
        self.order_books.iter()
            .find(|(k, _)| pre_trade::norm_symbol(k) == want)
            .map(|(_, ob)| chrono::Utc::now().timestamp_millis() - ob.timestamp)
    }

    /// Mid price for a symbol in either form ("XRP-USDT" / "XRPUSDT").
    fn mid_for(&self, symbol: &str) -> Option<f64> {
        let want = pre_trade::norm_symbol(symbol);
        self.order_books.iter()
            .find(|(k, _)| pre_trade::norm_symbol(k) == want)
            .and_then(|(_, ob)| ob.mid_price())
    }

    /// Checks every order must pass before it reaches the exchange (added after
    /// the 2026-11-27 XRP incident). Exits (reduce-only) only get the basic
    /// validation, so a protective sell is never blocked by an entry limit.
    async fn pre_trade_check(&mut self, req: &OrderRequest, owner: Option<usize>) -> std::result::Result<(), String> {
        crate::connector::paper::validate_order(req).map_err(|e| e.to_string())?;
        // On spot nothing is ever short, so a "reduce-only" BUY can't reduce
        // anything — it is an entry wearing the exit flag to skip every check
        // below (and the halt). Only allowed when trend shorts are enabled.
        if req.reduce_only && req.side == crate::models::order::OrderSide::Buy && !self.config.trend.trade_shorts {
            return Err("reduce-only BUY is not valid on spot".to_string());
        }
        if req.reduce_only {
            return Ok(());
        }
        // Entries must not be priced off a stale book (half-open socket, feed
        // stall): veto if the last book update is older than MAX_BOOK_AGE_MS.
        if let Some(age) = self.book_age_ms(&req.symbol) {
            if age > MAX_BOOK_AGE_MS {
                return Err(format!("price feed for {} is stale ({} s old)", req.symbol, age / 1000));
            }
        }
        let lim = self.pre_trade_limits;
        let mid = self.mid_for(&req.symbol);
        pre_trade::check_price_band(req, mid, &lim)?;

        // Per-strategy open-order cap on this symbol (counts only orders still
        // resting in the book).
        let open = self.connector.get_open_orders(&req.symbol).await.unwrap_or_default();
        if let Some(idx) = owner {
            let prefix = format!("owner:{}#", idx);
            let open_ids: HashSet<&str> = open.iter().map(|o| o.order_id.as_str()).collect();
            let sym = pre_trade::norm_symbol(&req.symbol);
            let mine = self.placed_orders.iter()
                .filter(|(cid, (s, oid))| cid.starts_with(&prefix)
                    && pre_trade::norm_symbol(s) == sym && open_ids.contains(oid.as_str()))
                .count();
            if mine >= lim.max_open_per_owner_symbol {
                return Err(format!("strategy {} already has {} open orders on {}", idx, mine, req.symbol));
            }
        }

        // Rolling per-symbol rate limit.
        let now_ms = chrono::Utc::now().timestamp_millis();
        if !self.order_rate.allow(&req.symbol, now_ms, lim.max_orders_per_sec) {
            return Err(format!("more than {} new orders in 1 s on {}", lim.max_orders_per_sec, req.symbol));
        }

        // Exposure cap (risk.max_base_exposure_pct) and cash check, counting coins
        // already held AND buy orders still resting — the XRP burst was invisible
        // to cash-only checks because none of its orders had filled yet.
        if req.side == crate::models::order::OrderSide::Buy {
            let Some(px) = req.price.filter(|p| *p > 0.0).or(mid) else { return Ok(()) };
            let balances = self.connector.get_balances().await.unwrap_or_default();
            let base = pre_trade::base_asset(&req.symbol);
            let held = balances.get(&base).copied().unwrap_or(0.0);
            let resting_buy_qty: f64 = open.iter()
                .filter(|o| o.side == crate::models::order::OrderSide::Buy)
                .map(|o| o.quantity)
                .sum();
            let resting_buy_usdt = resting_buy_qty * px;
            let usdt = balances.get("USDT").copied().unwrap_or(0.0) - resting_buy_usdt;
            let equity = self.capital.snapshot().total_equity;
            let order_usdt = req.quantity * px;
            if !self.risk.position_guard.can_place_order(held + resting_buy_qty, px, usdt, order_usdt, equity) {
                return Err(format!(
                    "exposure/cash limit: buy ${:.0} of {} with {:.4} held + {:.4} resting, ${:.0} free cash, equity ${:.0}",
                    order_usdt, base, held, resting_buy_qty, usdt, equity));
            }
        }
        Ok(())
    }

    /// Drop placed-order entries whose order is no longer in the book (filled,
    /// cancelled, rejected at fill time, or discarded when the paper book was
    /// re-seeded), so stale ids can't be cancelled or counted.
    async fn prune_placed_orders(&mut self) {
        let mut live: HashSet<String> = HashSet::new();
        let symbols: HashSet<String> = self.placed_orders.values().map(|(s, _)| s.clone()).collect();
        for s in symbols {
            for o in self.connector.get_open_orders(&s).await.unwrap_or_default() {
                live.insert(o.order_id);
            }
        }
        let before = self.placed_orders.len();
        self.placed_orders.retain(|_, (_, oid)| live.contains(oid));
        if self.placed_orders.len() != before {
            info!("Placed orders: pruned {} entries no longer in the book", before - self.placed_orders.len());
            self.save_placed_orders().await;
        }
    }

    /// Hourly reconciliation of the book against what strategies think they hold.
    /// Sends a Telegram alert per finding, at most once per 6 h per finding.
    async fn maybe_reconcile(&mut self, balances: &HashMap<String, f64>, equity: f64) {
        let free = self.capital.snapshot().free_capital;
        if free <= 0.0 {
            self.free_zero_since.get_or_insert_with(Instant::now);
        } else {
            self.free_zero_since = None;
        }
        let due = match self.last_reconcile {
            None => self.boot_at.elapsed() >= Duration::from_secs(600),
            Some(t) => t.elapsed() >= Duration::from_secs(3600),
        };
        if !due {
            return;
        }
        self.last_reconcile = Some(Instant::now());
        let (findings, _) = self.reconcile_findings(balances, equity).await;
        if findings.is_empty() {
            info!("Reconciliation OK: book matches strategy holdings");
            return;
        }
        for f in findings {
            warn!("RECONCILIATION: {}", f.message);
            let fresh = self.alert_last_sent.get(&f.key)
                .map_or(true, |t| t.elapsed() >= Duration::from_secs(6 * 3600));
            if fresh {
                self.alert_last_sent.insert(f.key.clone(), Instant::now());
                let tg = self.telegram.clone_for_signal();
                let msg = format!("⚠️ Book check: {}", f.message);
                tokio::spawn(async move { let _ = tg.send(&msg).await; });
            }
        }
    }

    /// Reconciliation findings plus a per-asset table (held vs strategy-owned).
    /// Shared by the hourly check and the on-demand /book_check.
    async fn reconcile_findings(&mut self, balances: &HashMap<String, f64>, equity: f64)
        -> (Vec<pre_trade::Finding>, Vec<serde_json::Value>)
    {
        let mut mids: HashMap<String, f64> = HashMap::new();
        for (pair, ob) in &self.order_books {
            if let Some(m) = ob.mid_price() {
                mids.insert(pre_trade::base_asset(pair), m);
            }
        }
        let mut tracked: HashMap<String, f64> = HashMap::new();
        for s in &self.strategies {
            *tracked.entry(pre_trade::base_asset(s.trading_pair())).or_insert(0.0) += s.tracked_base_qty();
        }
        if let Some(sig) = &self.signal {
            // The Rust mirror only reloads inside manage_positions, which returns
            // early while the Python listener owns positions — reload explicitly
            // so open spot-signal holdings count and don't read as "untracked".
            let mut mgr = sig.position_mgr().await;
            mgr.reload_state();
            for p in mgr.get_open_positions() {
                *tracked.entry(pre_trade::base_asset(&p.symbol)).or_insert(0.0) += p.amount - p.amount_closed;
            }
        }
        let zero_mins = self.free_zero_since.map(|t| (t.elapsed().as_secs() / 60) as i64);
        let findings = pre_trade::reconcile(balances, &mids, &tracked, equity, zero_mins, 0.5);
        let mut bases: Vec<&String> = mids.keys().collect();
        bases.sort();
        let assets = bases.into_iter().map(|b| {
            let held = balances.get(b).copied().unwrap_or(0.0);
            serde_json::json!({
                "asset": b, "held": held, "owned_by_strategies": tracked.get(b).copied().unwrap_or(0.0),
                "value_usdt": held * mids[b],
            })
        }).collect();
        (findings, assets)
    }

    /// On-demand reconciliation for GET /api/v1/book_check (Telegram /book_check).
    async fn book_check_now(&mut self) -> serde_json::Value {
        let balances = self.connector.get_balances().await.unwrap_or_default();
        let (equity, _) = Self::portfolio_equity_valued(&balances, &self.order_books, &self.fallback_prices());
        let (findings, assets) = self.reconcile_findings(&balances, equity).await;
        let snap = self.capital.snapshot();
        serde_json::json!({
            "ok": findings.is_empty(),
            "findings": findings.iter().map(|f| f.message.clone()).collect::<Vec<_>>(),
            "equity": equity,
            "usdt": balances.get("USDT").copied().unwrap_or(0.0),
            "free_capital": snap.free_capital,
            "assets": assets,
            "checked_at_ms": chrono::Utc::now().timestamp_millis(),
            "last_hourly_check_mins_ago": self.last_reconcile.map(|t| t.elapsed().as_secs() / 60),
        })
    }

    /// Remember a blocked order for /vetoes (bounded history).
    fn record_veto(&mut self, req: &OrderRequest, owner: Option<usize>, reason: &str) {
        self.ledger(serde_json::json!({"event": "vetoed", "client_order_id": req.client_order_id,
            "symbol": req.symbol, "side": format!("{:?}", req.side), "quantity": req.quantity,
            "price": req.price, "reason": reason}));
        let source = match owner.and_then(|i| self.strategies.get(i)) {
            Some(s) => format!("{} {}", s.name(), s.trading_pair()),
            None => "api/signal".to_string(),
        };
        self.vetoes.push_back(serde_json::json!({
            "ts_ms": chrono::Utc::now().timestamp_millis(),
            "source": source,
            "symbol": req.symbol,
            "side": format!("{:?}", req.side),
            "quantity": req.quantity,
            "price": req.price,
            "reason": reason,
        }));
        while self.vetoes.len() > VETO_HISTORY {
            self.vetoes.pop_front();
        }
    }

    /// Cancel resting orders strategies asked to cancel. Each entry is
    /// (strategy_index, client_id_as_strategy_set_it); the engine reconstructs
    /// the owner-tagged id it recorded at placement time.
    async fn process_cancels(&mut self, cancels: Vec<(usize, String)>) {
        let mut any_removed = false;
        for (idx, cid) in cancels {
            let tagged = format!("owner:{}#{}", idx, cid);
            if let Some((symbol, order_id)) = self.placed_orders.get(&tagged).cloned() {
                match self.connector.cancel_order(&symbol, &order_id).await {
                    Ok(()) => {
                        self.placed_orders.remove(&tagged);
                        any_removed = true;
                        self.ledger(serde_json::json!({"event": "cancelled", "client_order_id": tagged,
                            "order_id": order_id, "symbol": symbol, "reason": "strategy request"}));
                    }
                    Err(e) => warn!("Cancel failed for {} ({}): {}", symbol, cid, e),
                }
            }
        }
        if any_removed {
            self.save_placed_orders().await;
        }
    }

    /// Save bar buffers to disk for warm startup after restart
    async fn save_bar_buffers(&self) {
        let snap = self.bar_buffers.snapshot().await;
        let path = std::path::PathBuf::from("data/bar_buffers.json");
        let _ = tokio::fs::create_dir_all("data").await;
        if let Ok(json) = serde_json::to_string_pretty(&snap) {
            if let Err(e) = tokio::fs::write(&path, json).await {
                warn!("Failed to save bar buffers: {}", e);
            }
        }
    }

    /// Load bar buffers from disk. Returns set of pairs that were loaded.
    /// Fill missing closed bars for `pair` from REST when the newest cached bar
    /// is more than one interval behind `next_bar_ts` (the bar about to be
    /// appended) or, when None, behind the last bar that has closed by now.
    async fn backfill_bar_gap(&self, pair: &str, next_bar_ts: Option<i64>) {
        let Some(iv) = crate::bar_cache::interval_ms(&self.config.timeframe) else { return };
        let Some(last) = self.bar_buffers.last_timestamp(pair).await else { return };
        let now = chrono::Utc::now().timestamp_millis();
        let expected_next = last + iv;
        let target = next_bar_ts.unwrap_or_else(|| now - iv); // open time of the newest closed bar
        if target <= expected_next {
            return; // no gap
        }
        let missing = ((target - expected_next) / iv + 2).clamp(2, 1000) as u16;
        let symbol = pair.replace('-', "");
        match self.connector.get_klines(&symbol, &self.config.timeframe, missing).await {
            Ok(bars) => {
                let bars: Vec<Bar> = crate::bar_cache::closed_only(bars, now, iv).into_iter()
                    .filter(|b| next_bar_ts.map_or(true, |t| b.timestamp < t))
                    .collect();
                let added = self.bar_buffers.merge_newer(pair.to_string(), bars).await;
                if added > 0 {
                    warn!("Backfilled {} missed {} bar(s) for {} from REST", added, self.config.timeframe, pair);
                }
            }
            Err(e) => warn!("Bar gap backfill failed for {}: {}", pair, e),
        }
    }

    async fn load_bar_buffers(&self) -> std::collections::HashSet<String> {
        let path = std::path::PathBuf::from("data/bar_buffers.json");
        if !path.exists() { return std::collections::HashSet::new(); }

        let mut loaded = std::collections::HashSet::new();
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => {
                match serde_json::from_str::<std::collections::HashMap<String, Vec<Bar>>>(&content) {
                    Ok(buffers) => {
                        let count = buffers.len();
                        for (pair, bars) in &buffers {
                            let n = bars.len();
                            info!("Loaded {} cached bars for {}", n, pair);
                            loaded.insert(pair.clone());
                        }
                        // Use bulk_load which deduplicates no-dash/with-dash entries
                        self.bar_buffers.bulk_load(buffers).await;
                        info!("Bar buffers restored from disk ({} pairs)", count);
                    }
                    Err(e) => warn!("Failed to parse bar buffers: {}", e),
                }
            }
            Err(e) => warn!("Failed to read bar buffers: {}", e),
        }
        loaded
    }

    /// Persist placed_orders map so strategies can cancel their own resting
    /// orders across restarts (e.g. swing TP1 / hard stop placed before shutdown).
    /// Called after each insert (order placed) and remove (filled or canceled).
    async fn save_placed_orders(&self) {
        let path = std::path::PathBuf::from("data/placed_orders.json");
        let tmp = std::path::PathBuf::from("data/placed_orders.json.tmp");
        // Convert HashMap to sorted Vec of [cid, symbol, order_id] triples for
        // deterministic serialization (HashMap iteration order is non-deterministic
        // and would churn the file on every save).
        let mut entries: Vec<[&str; 3]> = self.placed_orders.iter()
            .map(|(cid, (sym, oid))| [cid.as_str(), sym.as_str(), oid.as_str()])
            .collect();
        entries.sort_by_key(|e| e[0]);
        if let Ok(json) = serde_json::to_string_pretty(&entries) {
            let _ = tokio::fs::create_dir_all("data").await;
            if tokio::fs::write(&tmp, json).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, &path).await;
            }
        }
    }

    /// Restore placed_orders from disk on startup.
    async fn load_placed_orders(&mut self) {
        let path = std::path::PathBuf::from("data/placed_orders.json");
        if !path.exists() { return; }
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => {
                match serde_json::from_str::<Vec<[String; 3]>>(&content) {
                    Ok(entries) => {
                        for entry in entries {
                            self.placed_orders.insert(
                                entry[0].clone(),
                                (entry[1].clone(), entry[2].clone()),
                            );
                        }
                        info!("Restored {} placed orders from disk", self.placed_orders.len());
                    }
                    Err(e) => warn!("Failed to parse placed orders: {}", e),
                }
            }
            Err(e) => warn!("Failed to read placed orders: {}", e),
        }
    }

    /// Replay loaded bars through strategies to restore indicator state
    async fn replay_bars_to_strategies(&mut self) {
        if self.bar_buffers.is_empty().await { return; }

        for strategy in &mut self.strategies {
            let pair = strategy.trading_pair().to_string();
            let bars = self.bar_buffers.get(&pair, 500).await;
            if !bars.is_empty() {
                if bars.len() >= 10 {
                    info!("Replaying {} bars to warm up {} on {}", bars.len(), strategy.name(), pair);
                    let balances = std::collections::HashMap::new();
                    // Feed bars with growing window so indicators can compute
                    // (strategies need 20+ bars to evaluate RSI/BB)
                    for (i, bar) in bars.iter().enumerate() {
                        let window_end = i + 1;
                        let window_start = window_end.saturating_sub(200);
                        let window = bars[window_start..window_end].to_vec();
                        let ctx = TickContext {
                            order_book: OrderBook {
                                symbol: pair.clone(),
                                bids: vec![],
                                asks: vec![],
                                timestamp: bar.timestamp,
                            },
                            recent_bars: window,
                            balances: balances.clone(),
                            open_orders: vec![],
                            regime: None, // No regime during warmup replay
                            regime_confidence: 0.0,
                            regime_model_version: None,
                            regime_artifact_sha256: None,
                            regime_feature_contract_hash: None,
                            regime_age_ms: None,
                            router_mode: None,
                            router_action: None,
                            router_engine: None,
                            router_size_mult: None,
                            timestamp: bar.timestamp,
                            capital: None,
                            replay: true,
                        };
                        let _ = strategy.on_tick(&ctx).await;
                    }
                    info!("{} on {} warmed up from cached bars", strategy.name(), pair);
                }
            }
        }
    }

    /// For paper trading: attempt to fill open orders at current mid-price,
    /// then dispatch fills to strategies via on_fill().
    async fn process_paper_fills(&mut self) -> Result<()> {
        // Collect fills from all orderbooks
        let mut fills_by_pair: Vec<(String, Fill)> = Vec::new();
        for (symbol, ob) in &self.order_books {
            if let Some(mid_price) = ob.mid_price() {
                let pair_fills = self.connector.try_fill_at_price(symbol, mid_price).await;
                for fill in pair_fills {
                    fills_by_pair.push((symbol.clone(), fill));
                }
            }
        }

        // Orders the paper exchange rejected at fill time (naked sell / unfunded
        // buy) — tell their strategies, even on ticks with no fills.
        for cid in self.connector.take_dropped_orders().await {
            self.notify_dropped(&cid, "rejected at fill time");
        }

        if fills_by_pair.is_empty() {
            return Ok(());
        }

        for (_ob_symbol, fill) in &fills_by_pair {
            info!("Paper fill: {} {} {} @ ${:.2}",
                fill.side, fill.quantity, fill.symbol, fill.price);
        }
        let fills: Vec<Fill> = fills_by_pair.into_iter().map(|(_, f)| f).collect();
        // Paper fills are always complete, so the order is consumed.
        self.route_fills(fills, true).await
    }

    /// Ledger each fill and hand it to the strategy that placed the order, then
    /// submit/cancel whatever the strategies return. `consumes_order`: the fill
    /// completes its order (paper), so forget the order id; live partial fills
    /// keep it until the poller reports the order done.
    async fn route_fills(&mut self, fills: Vec<Fill>, consumes_order: bool) -> Result<()> {
        for fill in &fills {
            self.ledger(serde_json::json!({"event": "filled", "client_order_id": fill.client_order_id,
                "order_id": fill.order_id, "fill_id": fill.fill_id, "symbol": fill.symbol,
                "side": format!("{:?}", fill.side), "price": fill.price, "quantity": fill.quantity, "fee": fill.fee}));
        }
        let fills_by_pair: Vec<(String, Fill)> = fills.into_iter().map(|f| (f.symbol.clone(), f)).collect();

        // Dispatch each fill to the strategy that PLACED the order (encoded in
        // client_order_id). Previously routing matched by symbol, which delivered
        // a grid fill to the trend/mean-reversion strategies on the same pair and
        // corrupted their state. Fall back to symbol routing only for legacy
        // fills that carry no owner tag.
        let mut all_orders = Vec::new();
        let mut all_cancels: Vec<(usize, String)> = Vec::new();
        let mut any_fill_removed = false;
        for (_ob_symbol, fill) in &fills_by_pair {
            // A resting order that filled is consumed — drop it from the cancel map.
            if consumes_order {
                if let Some(cid) = fill.client_order_id.as_deref() {
                    self.placed_orders.remove(cid);
                    any_fill_removed = true;
                }
            }
            match Self::owner_index(fill) {
                Some(idx) => {
                    if let Some(strategy) = self.strategies.get_mut(idx) {
                        match strategy.on_fill(fill).await {
                            Ok(orders) => all_orders.extend(Self::tag_owner(idx, orders)),
                            Err(e) => warn!("Strategy {} fill error: {}", strategy.name(), e),
                        }
                        for cid in strategy.pending_cancels() { all_cancels.push((idx, cid)); }
                    } else {
                        warn!("Fill owner index {} out of range for {}", idx, fill.symbol);
                    }
                }
                None => {
                    // No owner tag: an API / signal order, not a strategy's. It used
                    // to be routed to every strategy on the symbol, so a signal BUY
                    // fill could shrink a trend position. Book it, route it nowhere.
                    info!("Untagged fill (API/signal order {:?}) on {} — not routed to strategies",
                        fill.client_order_id, fill.symbol);
                }
            }
        }
        if any_fill_removed {
            self.save_placed_orders().await;
        }
        self.submit_orders(all_orders).await?;
        self.process_cancels(all_cancels).await;

        Ok(())
    }

    /// LIVE only (paper fills via process_paper_fills): every 5 s ask the venue
    /// about every tracked order and route new fills. There is no user-data
    /// stream yet; without this, live strategies never received a fill.
    async fn poll_live_orders(&mut self) -> Result<()> {
        if self.config.exchange.testnet || self.placed_orders.is_empty() {
            return Ok(());
        }
        if self.last_live_poll.map_or(false, |t| t.elapsed() < Duration::from_secs(5)) {
            return Ok(());
        }
        self.last_live_poll = Some(Instant::now());
        let tracked: Vec<(String, String, String)> = self.placed_orders.iter()
            .map(|(tag, (sym, oid))| (tag.clone(), sym.clone(), oid.clone()))
            .collect();
        let (fills, dropped, done) = self.connector.poll_order_updates(&tracked).await;
        for tag in dropped {
            self.notify_dropped(&tag, "ended without a full fill (cancelled/rejected/expired)");
        }
        let mut changed = false;
        for tag in done {
            changed |= self.placed_orders.remove(&tag).is_some();
        }
        if changed {
            self.save_placed_orders().await;
        }
        if !fills.is_empty() {
            self.route_fills(fills, false).await?;
        }
        Ok(())
    }

    /// Round an order to the pair's exchange rules before it is checked and
    /// sent: quantity down to the step size, limit price to the tick size (buys
    /// down, sells up), and reject anything under the minimum order value. The
    /// paper book accepted any precision, hiding this until real orders bounced.
    fn normalize_order(&self, req: &mut OrderRequest) -> std::result::Result<(), String> {
        let want = pre_trade::norm_symbol(&req.symbol);
        let Some(pc) = self.config.pairs.values().find(|p| pre_trade::norm_symbol(&p.symbol) == want) else {
            return Ok(()); // not a configured pair (e.g. an API order) — leave as is
        };
        let floor_to = |v: f64, step: f64| if step > 0.0 { (v / step + 1e-9).floor() * step } else { v };
        let ceil_to = |v: f64, step: f64| if step > 0.0 { (v / step - 1e-9).ceil() * step } else { v };
        req.quantity = floor_to(req.quantity, pc.step_size);
        if req.quantity <= 0.0 {
            return Err(format!("quantity below the {} step size {}", req.symbol, pc.step_size));
        }
        if let Some(p) = req.price {
            if matches!(req.order_type, OrderTypeReq::Limit | OrderTypeReq::LimitMaker) {
                req.price = Some(match req.side {
                    crate::models::order::OrderSide::Buy => floor_to(p, pc.tick_size),
                    crate::models::order::OrderSide::Sell => ceil_to(p, pc.tick_size),
                });
            }
        }
        if let OrderTypeReq::StopMarket { stop_price } = req.order_type {
            req.order_type = OrderTypeReq::StopMarket { stop_price: floor_to(stop_price, pc.tick_size) };
        }
        let px = req.price.or_else(|| self.mid_for(&req.symbol)).unwrap_or(0.0);
        if px > 0.0 && req.quantity * px < MIN_ORDER_NOTIONAL {
            return Err(format!("order value ${:.2} below the ${:.0} minimum", req.quantity * px, MIN_ORDER_NOTIONAL));
        }
        Ok(())
    }

    /// Given a WebSocket symbol like "DOGEUSDT", find the config pair key "DOGE-USDT".
    fn find_pair_for_symbol(&self, ws_symbol: &str) -> Option<String> {
        let ws_upper = ws_symbol.to_uppercase();
        for (pair_key, _) in self.config.pairs.iter() {
            if pair_key.replace('-', "").to_uppercase() == ws_upper {
                return Some(pair_key.clone());
            }
        }
        None
    }

}

#[cfg(test)]
mod tests {
    //! Engine-level tests for the routing gate (Task 4). These live inside the
    //! engine module so they can build an `Engine` via struct literal — bypassing
    //! `Engine::new`'s 9-argument signature — and exercise `tick_strategies`
    //! directly with a controlled `RoutingCache` and mock strategies.

    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;
    use parking_lot::Mutex;
    use crate::strategy::StrategyStatus;
    use crate::models::order::OrderSide;
    use crate::connector::types::OrderStatus;

    /// Records `set_paused` / `force_flat` calls so the test can assert on them
    /// after the strategies have been moved into the Engine.
    #[derive(Clone, Default)]
    struct CallLog {
        paused: Option<bool>,
        flat_called: bool,
    }

    /// Minimal Strategy impl for routing-gate tests. Records pause + flat calls
    /// into a shared `Arc<Mutex<CallLog>>` so the test can read them back, and
    /// also echoes them through `status()` so the engine's status-cache path
    /// (exercised at the end of tick_strategies) has something to consume.
    struct MockStrategy {
        name: String,
        pair: String,
        log: Arc<Mutex<CallLog>>,
    }

    impl MockStrategy {
        fn new(name: &str, log: Arc<Mutex<CallLog>>) -> Self {
            Self {
                name: name.into(),
                pair: "TESTUSDT".into(),
                log,
            }
        }
    }

    #[async_trait]
    impl Strategy for MockStrategy {
        fn name(&self) -> &str { &self.name }
        fn trading_pair(&self) -> &str { &self.pair }

        async fn on_tick(&mut self, _ctx: &TickContext) -> Result<Vec<OrderRequest>> {
            Ok(vec![])
        }
        async fn on_fill(&mut self, _fill: &Fill) -> Result<Vec<OrderRequest>> {
            Ok(vec![])
        }
        async fn on_start(&mut self) -> Result<Vec<OrderRequest>> { Ok(vec![]) }
        async fn on_stop(&mut self) -> Result<()> { Ok(()) }

        fn set_paused(&mut self, paused: bool) {
            self.log.lock().paused = Some(paused);
        }
        fn force_flat(&mut self) {
            self.log.lock().flat_called = true;
        }

        fn status(&self) -> StrategyStatus {
            let log = self.log.lock();
            let state = match log.paused {
                Some(true) => "Paused",
                Some(false) => "Active",
                None => "Idle",
            };
            StrategyStatus {
                name: self.name.clone(),
                pair: self.pair.clone(),
                state: state.into(),
                pnl: 0.0,
                open_orders: 0,
                details: if log.flat_called { "force_flat called".into() } else { String::new() },
            }
        }
    }

    /// Mock Connector that returns empty results for everything. tick_strategies
    /// only calls `get_balances` on it; the rest are required by the trait.
    struct NullConnector;
    #[async_trait]
    impl Connector for NullConnector {
        async fn place_order(&self, _req: &OrderRequest) -> Result<OrderResponse> {
            Ok(OrderResponse {
                order_id: String::new(),
                client_order_id: None,
                symbol: String::new(),
                side: OrderSide::Buy,
                price: 0.0,
                quantity: 0.0,
                status: OrderStatus::New,
            })
        }
        async fn cancel_order(&self, _symbol: &str, _order_id: &str) -> Result<()> { Ok(()) }
        async fn cancel_all_orders(&self, _symbol: &str) -> Result<Vec<CancelResult>> { Ok(vec![]) }
        async fn get_balances(&self) -> Result<HashMap<String, f64>> { Ok(HashMap::new()) }
        async fn get_open_orders(&self, _symbol: &str) -> Result<Vec<OpenOrder>> { Ok(vec![]) }
        async fn get_order_book(&self, _symbol: &str, _limit: u16) -> Result<OrderBook> {
            Ok(OrderBook { symbol: String::new(), bids: vec![], asks: vec![], timestamp: 0 })
        }
        async fn get_klines(&self, _symbol: &str, _interval: &str, _limit: u16)
            -> Result<Vec<crate::models::bar::Bar>> { Ok(vec![]) }
    }

    struct FailingCancelConnector {
        calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl Connector for FailingCancelConnector {
        async fn place_order(&self, _req: &OrderRequest) -> Result<OrderResponse> {
            Ok(OrderResponse {
                order_id: String::new(),
                client_order_id: None,
                symbol: String::new(),
                side: OrderSide::Buy,
                price: 0.0,
                quantity: 0.0,
                status: OrderStatus::New,
            })
        }
        async fn cancel_order(&self, symbol: &str, order_id: &str) -> Result<()> {
            self.calls.lock().push((symbol.to_string(), order_id.to_string()));
            Err(anyhow::anyhow!("cancel failed"))
        }
        async fn cancel_all_orders(&self, _symbol: &str) -> Result<Vec<CancelResult>> { Ok(vec![]) }
        async fn get_balances(&self) -> Result<HashMap<String, f64>> { Ok(HashMap::new()) }
        async fn get_open_orders(&self, _symbol: &str) -> Result<Vec<OpenOrder>> { Ok(vec![]) }
        async fn get_order_book(&self, _symbol: &str, _limit: u16) -> Result<OrderBook> {
            Ok(OrderBook { symbol: String::new(), bids: vec![], asks: vec![], timestamp: 0 })
        }
        async fn get_klines(&self, _symbol: &str, _interval: &str, _limit: u16)
            -> Result<Vec<crate::models::bar::Bar>> { Ok(vec![]) }
    }

    /// Build a minimal Engine via struct literal. tick_strategies touches
    /// `capital`, `connector`, `order_books`, `regime_cache`, `routing_cache`,
    /// `status_cache`, and `strategies` — the rest are seeded empty/default.
    fn minimal_engine(
        strategies: Vec<Box<dyn Strategy>>,
        routing_cache: RoutingCache,
    ) -> Engine {
        let path = format!(
            "{}/../config/strategy.yaml",
            env!("CARGO_MANIFEST_DIR")
        );
        let price_verifier: Arc<dyn PriceVerifier> =
            Arc::new(crate::connector::price_verify::BinancePriceVerifier::new());
        let (verify_request_tx, verify_request_rx) = mpsc::channel(32);
        let (verify_result_tx, verify_result_rx) = mpsc::channel(32);
        spawn_price_verifier_worker(verify_request_rx, verify_result_tx);
        let mut config = AppConfig::load(&path).expect("strategy.yaml must load");
        // Existing routing unit tests exercise the explicit live path.
        config.routing.mode = "live".to_string();
        Engine {
            config,
            connector: Arc::new(NullConnector),
            strategies,
            risk: RiskManager::new(
                crate::risk::PositionGuard::new(100.0, 10.0, 10_000.0),
                crate::risk::CircuitBreaker::new(50.0, 10.0),
            ),
            telegram: TelegramBot::new("dummy_token", "dummy_chat"),
            signal: None,
            bar_buffers: BarCache::new(),
            order_books: HashMap::new(),
            price_filter: crate::price_filter::PriceFilter::new(),
            price_verifier,
            price_verify_tx: verify_request_tx,
            price_verify_rx: verify_result_rx,
            price_verifying: HashSet::new(),
            price_generation: HashMap::new(),
            pending_verification_books: HashMap::new(),
            status_cache: StrategyStatusCache::new(),
            regime_cache: RegimeCache::new("/tmp/test_engine_regime.json", 0),
            routing_cache,
            capital: CapitalManager::new(20.0),
            last_risk_save: None,
            invariant_first_pass_logged: false,
            last_mids: HashMap::new(),
            last_unpriced_warn: None,
            placed_orders: HashMap::new(),
            api_commands: None,
            pre_trade_limits: PreTradeLimits::default(),
            order_rate: OrderRateLimiter::default(),
            boot_at: Instant::now(),
            last_reconcile: None,
            free_zero_since: None,
            alert_last_sent: HashMap::new(),
            vetoes: std::collections::VecDeque::new(),
            ledger_path: std::env::temp_dir().join("test_engine_ledger.jsonl"),
            last_live_poll: None,
        }
    }
    fn test_book(symbol: &str, mid: f64) -> OrderBook {
        OrderBook {
            symbol: symbol.into(),
            bids: vec![(mid - 1.0, 1.0)],
            asks: vec![(mid + 1.0, 1.0)],
            timestamp: 0,
        }
    }

    fn test_order(symbol: &str, reduce_only: bool) -> OrderRequest {
        OrderRequest {
            symbol: symbol.into(),
            // On spot an exit is a SELL; a reduce-only BUY is rejected.
            side: if reduce_only { OrderSide::Sell } else { OrderSide::Buy },
            order_type: OrderTypeReq::Limit,
            price: Some(500.0),
            quantity: 1.0,
            time_in_force: Some(TimeInForceReq::Gtc),
            client_order_id: None,
            reduce_only,
        }
    }

    #[tokio::test]
    async fn suspect_pair_vetoes_entries_but_allows_reduce_only_exits() {
        let routing = RoutingCache::new("/tmp/test_engine_price_veto.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let baseline = test_book("BNB-USDT", 580.0);
        let spike = test_book("BNB-USDT", 497.0);
        engine.order_books.insert("BNB-USDT".into(), baseline.clone());
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &baseline, &engine.config.price_integrity),
            FilterDecision::Accept
        );
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &spike, &engine.config.price_integrity),
            FilterDecision::SuspectNewVerify
        );

        let connector = Arc::new(RecordingConnector::default());
        let placed = connector.placed.clone();
        engine.connector = connector;
        engine
            .submit_orders(vec![
                test_order("BNBUSDT", false),
                test_order("BNBUSDT", true),
            ])
            .await
            .expect("order submission must complete");

        let placed = placed.lock();
        assert_eq!(placed.len(), 1);
        assert!(placed[0].reduce_only);
    }

    #[tokio::test]
    async fn confirmed_verification_reprocesses_and_publishes_suspect_book() {
        let routing = RoutingCache::new("/tmp/test_engine_price_confirm.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let baseline = test_book("BNB-USDT", 580.0);
        let suspect = test_book("BNB-USDT", 497.0);
        engine.order_books.insert("BNB-USDT".into(), baseline.clone());
        engine.price_filter.observe("BNB-USDT", &baseline, &engine.config.price_integrity);
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &suspect, &engine.config.price_integrity),
            FilterDecision::SuspectNewVerify
        );
        engine.price_verifying.insert("BNB-USDT".into());

        engine
            .handle_price_verification(PriceVerifyCompletion {
                symbol: "BNB-USDT".into(),
                book: suspect,
                result: VerifyResult::Confirmed,
                generation: 0,
                filter_mid: 497.0,
            })
            .await
            .expect("verification result must complete");

        assert!(!engine.price_filter.is_suspect("BNB-USDT"));
        assert_eq!(
            validated_mid(engine.order_books.get("BNB-USDT").expect("book published")),
            Some(497.0)
        );
    }
    #[tokio::test]
    async fn stale_verification_requeues_latest_suspect_book() {
        let routing = RoutingCache::new("/tmp/test_engine_price_stale.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let baseline = test_book("BNB-USDT", 580.0);
        let first = test_book("BNB-USDT", 497.0);
        let latest = test_book("BNB-USDT", 470.0);
        engine.order_books.insert("BNB-USDT".into(), baseline.clone());
        engine.price_filter.observe("BNB-USDT", &baseline, &engine.config.price_integrity);
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &first, &engine.config.price_integrity),
            FilterDecision::SuspectNewVerify
        );
        let first_generation = engine.remember_pending_verification(
            "BNB-USDT",
            first.clone(),
            497.0,
        );
        engine.price_verifying.insert("BNB-USDT".into());
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &latest, &engine.config.price_integrity),
            FilterDecision::HoldSuspect
        );
        let latest_generation = engine.remember_pending_verification(
            "BNB-USDT",
            latest,
            470.0,
        );

        engine
            .handle_price_verification(PriceVerifyCompletion {
                symbol: "BNB-USDT".into(),
                book: first,
                result: VerifyResult::Confirmed,
                generation: first_generation,
                filter_mid: 497.0,
            })
            .await
            .expect("stale verification must complete");

        assert_eq!(
            validated_mid(engine.order_books.get("BNB-USDT").expect("latest book accepted")),
            Some(470.0)
        );
        assert!(!engine.price_verifying.contains("BNB-USDT"));
        assert!(!engine.pending_verification_books.contains_key("BNB-USDT"));
    }
    #[tokio::test]
    async fn denied_stale_result_requeues_and_confirms_latest_book() {
        let routing = RoutingCache::new("/tmp/test_engine_price_denied_stale.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let baseline = test_book("BNB-USDT", 580.0);
        let first = test_book("BNB-USDT", 497.0);
        let latest = test_book("BNB-USDT", 496.0);
        engine.order_books.insert("BNB-USDT".into(), baseline.clone());
        engine.price_filter.observe("BNB-USDT", &baseline, &engine.config.price_integrity);
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &first, &engine.config.price_integrity),
            FilterDecision::SuspectNewVerify
        );
        let first_generation = engine.remember_pending_verification(
            "BNB-USDT",
            first.clone(),
            497.0,
        );
        engine.price_verifying.insert("BNB-USDT".into());
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &latest, &engine.config.price_integrity),
            FilterDecision::HoldSuspect
        );
        let latest_generation = engine.remember_pending_verification(
            "BNB-USDT",
            latest.clone(),
            496.0,
        );

        engine
            .handle_price_verification(PriceVerifyCompletion {
                symbol: "BNB-USDT".into(),
                book: first,
                result: VerifyResult::Denied,
                generation: first_generation,
                filter_mid: 497.0,
            })
            .await
            .expect("denied verification must complete");
        assert!(engine.price_verifying.contains("BNB-USDT"));

        engine
            .handle_price_verification(PriceVerifyCompletion {
                symbol: "BNB-USDT".into(),
                book: latest,
                result: VerifyResult::Confirmed,
                generation: latest_generation,
                filter_mid: 497.0,
            })
            .await
            .expect("replacement verification must complete");
        assert!(!engine.price_filter.is_suspect("BNB-USDT"));
        assert_eq!(
            validated_mid(engine.order_books.get("BNB-USDT").expect("latest book published")),
            Some(496.0)
        );
    }


    #[tokio::test]
    async fn api_entries_are_vetoed_for_suspect_pairs() {
        let routing = RoutingCache::new("/tmp/test_engine_api_price_veto.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let baseline = test_book("BNB-USDT", 580.0);
        let spike = test_book("BNB-USDT", 497.0);
        engine.price_filter.observe("BNB-USDT", &baseline, &engine.config.price_integrity);
        assert_eq!(
            engine.price_filter.observe("BNB-USDT", &spike, &engine.config.price_integrity),
            FilterDecision::SuspectNewVerify
        );
        let connector = Arc::new(RecordingConnector::default());
        let placed = connector.placed.clone();
        engine.connector = connector;

        assert!(engine.place_api_order(test_order("BNBUSDT", false)).await.is_err());
        assert!(placed.lock().is_empty());
    }



    #[tokio::test]
    async fn test_routing_pauses_non_active_strategies() {
        // Two strategies sharing the same pair so both look up the same (empty)
        // order book entry in tick_strategies. Each writes to its own CallLog.
        let grid_log = Arc::new(Mutex::new(CallLog::default()));
        let trend_log = Arc::new(Mutex::new(CallLog::default()));

        let routing = RoutingCache::new("/tmp/test_engine_routing.json", 0);
        routing.update(crate::strategy::routing_cache::RoutingUpdate {
            active_engine: "grid".into(),
            size_mult: 1.0,
            flat: false,
        }).await;

        let mut engine = minimal_engine(
            vec![
                Box::new(MockStrategy::new("grid", grid_log.clone())),
                Box::new(MockStrategy::new("trend", trend_log.clone())),
            ],
            routing,
        );

        engine.tick_strategies().await.expect("tick must complete");

        assert_eq!(grid_log.lock().paused, Some(false),
            "active engine (grid) must be unpaused");
        assert_eq!(trend_log.lock().paused, Some(true),
            "non-active engine (trend) must be paused");
        // flat=false ⇒ neither should have force_flat called.
        assert!(!grid_log.lock().flat_called);
        assert!(!trend_log.lock().flat_called);
    }

    #[tokio::test]
    async fn test_routing_flat_calls_force_flat_on_all_strategies() {
        let grid_log = Arc::new(Mutex::new(CallLog::default()));
        let trend_log = Arc::new(Mutex::new(CallLog::default()));

        let routing = RoutingCache::new("/tmp/test_engine_routing_flat.json", 0);
        routing.update(crate::strategy::routing_cache::RoutingUpdate {
            active_engine: "grid".into(),
            size_mult: 1.0,
            flat: true,
        }).await;

        let mut engine = minimal_engine(
            vec![
                Box::new(MockStrategy::new("grid", grid_log.clone())),
                Box::new(MockStrategy::new("trend", trend_log.clone())),
            ],
            routing,
        );

        engine.tick_strategies().await.expect("tick must complete");

        // Even the active engine must be force_flat'd when flat=true.
        assert!(grid_log.lock().flat_called,
            "active engine must still be force_flat'd when flat=true");
        assert!(trend_log.lock().flat_called,
            "non-active engine must be force_flat'd when flat=true");
    }

    #[tokio::test]
    async fn test_routing_unknown_engine_does_not_freeze_fleet() {
        // Regression: "swing" was removed from the fleet (swing.rs deleted) but
        // the on-disk PPO policy can still emit swing actions. An unknown
        // active_engine must NOT pause every strategy (which would freeze the
        // whole fleet) — it must be ignored so strategies keep running under
        // their own gates, exactly as if no routing decision had been pushed.
        let grid_log = Arc::new(Mutex::new(CallLog::default()));
        let trend_log = Arc::new(Mutex::new(CallLog::default()));

        let routing = RoutingCache::new("/tmp/test_engine_routing_unknown.json", 0);
        routing.update(crate::strategy::routing_cache::RoutingUpdate {
            active_engine: "swing".into(), // not instantiated in this engine
            size_mult: 1.0,
            flat: false,
        }).await;

        let mut engine = minimal_engine(
            vec![
                Box::new(MockStrategy::new("grid", grid_log.clone())),
                Box::new(MockStrategy::new("trend", trend_log.clone())),
            ],
            routing,
        );

        engine.tick_strategies().await.expect("tick must complete");

        assert_eq!(grid_log.lock().paused, None,
            "unknown engine must not pause any strategy (would freeze the fleet)");
        assert_eq!(trend_log.lock().paused, None);
        assert!(!grid_log.lock().flat_called);
        assert!(!trend_log.lock().flat_called);
    }

    #[tokio::test]
    async fn test_no_routing_decision_leaves_strategies_unchanged() {
        // No routing push ⇒ no set_paused call, no force_flat call. This guards
        // against the gate accidentally pausing everything when the router is
        // offline (e.g. on cold start before Python has pushed anything).
        let grid_log = Arc::new(Mutex::new(CallLog::default()));
        let trend_log = Arc::new(Mutex::new(CallLog::default()));

        let routing = RoutingCache::new("/tmp/test_engine_routing_empty.json", 0);
        // Deliberately no update() — cache returns None.

        let mut engine = minimal_engine(
            vec![
                Box::new(MockStrategy::new("grid", grid_log.clone())),
                Box::new(MockStrategy::new("trend", trend_log.clone())),
            ],
            routing,
        );

        engine.tick_strategies().await.expect("tick must complete");

        assert_eq!(grid_log.lock().paused, None,
            "no routing ⇒ set_paused must not be called");
        assert_eq!(trend_log.lock().paused, None);
        assert!(!grid_log.lock().flat_called);
        assert!(!trend_log.lock().flat_called);
    }

    #[tokio::test]
    async fn test_shadow_mode_ignores_sentinel_routing_cache() {
        let grid_log = Arc::new(Mutex::new(CallLog::default()));
        let trend_log = Arc::new(Mutex::new(CallLog::default()));
        let routing = RoutingCache::new("/tmp/test_engine_routing_shadow.json", 0);
        routing.update(crate::strategy::routing_cache::RoutingUpdate {
            active_engine: "grid".into(),
            size_mult: 1.5,
            flat: true,
        }).await;

        let mut engine = minimal_engine(
            vec![
                Box::new(MockStrategy::new("grid", grid_log.clone())),
                Box::new(MockStrategy::new("trend", trend_log.clone())),
            ],
            routing,
        );
        engine.config.routing.mode = "shadow".to_string();
        engine.tick_strategies().await.expect("shadow tick must complete");

        assert_eq!(grid_log.lock().paused, None);
        assert_eq!(trend_log.lock().paused, None);
        assert!(!grid_log.lock().flat_called);
        assert!(!trend_log.lock().flat_called);
    }

    #[tokio::test]
    async fn test_failed_cancel_keeps_placed_order_mapping() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let routing = RoutingCache::new("/tmp/test_engine_cancel_mapping.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        engine.connector = Arc::new(FailingCancelConnector { calls: calls.clone() });
        engine.placed_orders.insert(
            "owner:0#swing-tp1".into(),
            ("BTCUSDT".into(), "exchange-order-1".into()),
        );

        engine.process_cancels(vec![(0, "swing-tp1".into())]).await;

        assert_eq!(calls.lock().as_slice(), &[("BTCUSDT".into(), "exchange-order-1".into())]);
        assert!(
            engine.placed_orders.contains_key("owner:0#swing-tp1"),
            "mapping must remain retryable when exchange cancel fails",
        );
    }

    #[derive(Default)]
    struct RecordingConnector {
        placed: Arc<Mutex<Vec<OrderRequest>>>,
        cancelled: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl Connector for RecordingConnector {
        async fn place_order(&self, req: &OrderRequest) -> Result<OrderResponse> {
            self.placed.lock().push(req.clone());
            Ok(OrderResponse {
                order_id: "exchange-api-1".into(),
                client_order_id: req.client_order_id.clone(),
                symbol: req.symbol.clone(),
                side: req.side,
                price: req.price.unwrap_or(0.0),
                quantity: req.quantity,
                status: OrderStatus::New,
            })
        }

        async fn cancel_order(&self, symbol: &str, order_id: &str) -> Result<()> {
            self.cancelled.lock().push((symbol.to_string(), order_id.to_string()));
            Ok(())
        }

        async fn cancel_all_orders(&self, symbol: &str) -> Result<Vec<CancelResult>> {
            Ok(vec![CancelResult { order_id: "cancel-all-1".into(), symbol: symbol.into() }])
        }

        async fn get_balances(&self) -> Result<HashMap<String, f64>> {
            // Funded, so API buys in these tests pass the pre-trade cash check.
            Ok(HashMap::from([("USDT".to_string(), 100_000.0)]))
        }
        async fn get_open_orders(&self, _symbol: &str) -> Result<Vec<OpenOrder>> { Ok(vec![]) }
        async fn get_order_book(&self, _symbol: &str, _limit: u16) -> Result<OrderBook> {
            Ok(OrderBook { symbol: String::new(), bids: vec![], asks: vec![], timestamp: 0 })
        }
        async fn get_klines(&self, _symbol: &str, _interval: &str, _limit: u16)
            -> Result<Vec<crate::models::bar::Bar>> { Ok(vec![]) }
    }

    #[tokio::test]
    async fn test_api_place_order_command_uses_engine_tracking() {
        let routing = RoutingCache::new("/tmp/test_engine_api_place.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let connector = Arc::new(RecordingConnector::default());
        let placed = connector.placed.clone();
        engine.connector = connector;
        let (respond_to, response) = tokio::sync::oneshot::channel();

        engine.handle_api_command(EngineCommand::PlaceOrder {
            req: OrderRequest {
                symbol: "BTCUSDT".into(),
                side: OrderSide::Buy,
                order_type: OrderTypeReq::Limit,
                price: Some(50000.0),
                quantity: 0.001,
                time_in_force: Some(TimeInForceReq::Gtc),
                client_order_id: Some("api-client-1".into()),
                reduce_only: false,
            },
            respond_to,
        }).await;

        let resp = response.await.unwrap().unwrap();
        assert_eq!(resp.order_id, "exchange-api-1");
        assert_eq!(placed.lock().len(), 1);
        assert_eq!(
            engine.placed_orders.get("api-client-1"),
            Some(&("BTCUSDT".into(), "exchange-api-1".into())),
            "API orders with client IDs must be tracked by Engine for later cancel/fill cleanup",
        );
    }

    #[tokio::test]
    async fn test_api_cancel_command_removes_engine_tracking_after_success() {
        let routing = RoutingCache::new("/tmp/test_engine_api_cancel.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let connector = Arc::new(RecordingConnector::default());
        let cancelled = connector.cancelled.clone();
        engine.connector = connector;
        engine.placed_orders.insert(
            "api-client-1".into(),
            ("BTCUSDT".into(), "exchange-api-1".into()),
        );
        let (respond_to, response) = tokio::sync::oneshot::channel();

        engine.handle_api_command(EngineCommand::CancelOrder {
            symbol: "BTCUSDT".into(),
            order_id: "exchange-api-1".into(),
            respond_to,
        }).await;

        response.await.unwrap().unwrap();
        assert_eq!(cancelled.lock().as_slice(), &[("BTCUSDT".into(), "exchange-api-1".into())]);
        assert!(
            !engine.placed_orders.contains_key("api-client-1"),
            "Engine should remove API order mapping only after connector cancel succeeds",
        );
    }

    #[tokio::test]
    async fn test_api_cancel_all_command_removes_engine_tracking_for_symbol() {
        let routing = RoutingCache::new("/tmp/test_engine_api_cancel_all.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let connector = Arc::new(RecordingConnector::default());
        engine.connector = connector;
        engine.placed_orders.insert(
            "api-btc".into(),
            ("BTCUSDT".into(), "exchange-btc".into()),
        );
        engine.placed_orders.insert(
            "api-eth".into(),
            ("ETHUSDT".into(), "exchange-eth".into()),
        );
        let (respond_to, response) = tokio::sync::oneshot::channel();

        engine.handle_api_command(EngineCommand::CancelAllOrders {
            symbol: "BTCUSDT".into(),
            respond_to,
        }).await;

        let results = response.await.unwrap().unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            !engine.placed_orders.contains_key("api-btc"),
            "Engine should remove same-symbol mappings after successful cancel-all",
        );
        assert!(
            engine.placed_orders.contains_key("api-eth"),
            "Engine must not remove mappings for other symbols",
        );
    }

    /// Task 6 boot test: when `data/routing_cache.json` exists at startup, the
    /// engine's `routing_cache` field must load it (mirrors the regime cache's
    /// boot load). This proves the file-fallback path works through the Engine
    /// — the production wire-up is `Engine::run()` calling
    /// `self.routing_cache.load_from_file().await` right after the regime load.
    #[tokio::test]
    async fn test_engine_loads_routing_from_file() {
        let path = "/tmp/test_engine_routing_boot.json";
        let entry = crate::strategy::routing_cache::RoutingEntry {
            active_engine: "trend".into(),
            size_mult: 1.0,
            flat: false,
            timestamp: chrono::Utc::now().timestamp_millis(),
        };
        std::fs::write(path, serde_json::to_string_pretty(&entry).unwrap())
            .expect("write routing_cache.json fixture");

        // Build an Engine whose routing_cache points at the fixture file. The
        // minimal_engine helper seeds an empty strategy vec — we don't tick.
        let routing = RoutingCache::new(path, 0);
        let engine = minimal_engine(vec![], routing);

        // Mirror what Engine::run() does at boot (right after regime_cache load).
        engine.routing_cache.load_from_file().await;

        let loaded = engine.routing_cache.get().await
            .expect("routing entry must be loaded from file");
        assert_eq!(loaded.active_engine, "trend");
        assert_eq!(loaded.size_mult, 1.0);
        assert!(!loaded.flat);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn test_api_buy_is_blocked_by_pre_trade_cash_check_when_unfunded() {
        let routing = RoutingCache::new("/tmp/test_engine_api_unfunded.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        engine.connector = Arc::new(crate::connector::paper::PaperTradeConnector::new(HashMap::new()));
        let req = OrderRequest {
            symbol: "BTCUSDT".into(), side: OrderSide::Buy, order_type: OrderTypeReq::Market,
            price: Some(50_000.0), quantity: 1.0, time_in_force: None,
            client_order_id: Some("api-unfunded".into()), reduce_only: false,
        };
        let err = engine.place_api_order(req).await.unwrap_err().to_string();
        assert!(err.contains("exposure/cash limit"), "{err}");
    }

    #[tokio::test]
    async fn test_strategy_order_burst_is_stopped() {
        let routing = RoutingCache::new("/tmp/test_engine_burst.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let paper = Arc::new(crate::connector::paper::PaperTradeConnector::new(
            HashMap::from([("USDT".to_string(), 1_000_000.0)])));
        engine.connector = paper.clone();
        let mk = |i: usize| OrderRequest {
            symbol: "XRPUSDT".into(), side: OrderSide::Buy, order_type: OrderTypeReq::Limit,
            price: Some(0.97), quantity: 100.0, time_in_force: None,
            client_order_id: Some(format!("owner:0#trend_XRP-USDT_entry_{i}")), reduce_only: false,
        };
        engine.submit_orders((0..144).map(mk).collect()).await.unwrap();
        let open = paper.get_open_orders("XRPUSDT").await.unwrap().len();
        assert!(open <= 20, "rate limit / open-order cap must stop the 144-order burst, got {open}");
    }

    #[test]
    fn owner_of_cid_parses_engine_tags() {
        assert_eq!(Engine::owner_of_cid("owner:2#trend_XRP-USDT_entry_3"), Some(2));
        assert_eq!(Engine::owner_of_cid("owner:0#"), Some(0));
        assert_eq!(Engine::owner_of_cid("sig_ENA_USDT_1"), None);
    }

    async fn ask(engine: &mut Engine, book: bool) -> serde_json::Value {
        let (respond_to, response) = tokio::sync::oneshot::channel();
        let cmd = if book { EngineCommand::BookCheck { respond_to } } else { EngineCommand::RecentVetoes { respond_to } };
        engine.handle_api_command(cmd).await;
        response.await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn test_vetoes_command_lists_blocked_orders_newest_first() {
        let routing = RoutingCache::new("/tmp/test_engine_vetoes.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        engine.connector = Arc::new(crate::connector::paper::PaperTradeConnector::new(
            HashMap::from([("USDT".to_string(), 1_000_000.0)])));
        let mk = |i: usize| OrderRequest {
            symbol: "XRPUSDT".into(), side: OrderSide::Buy, order_type: OrderTypeReq::Limit,
            price: Some(0.97), quantity: 100.0, time_in_force: None,
            client_order_id: Some(format!("owner:0#e{i}")), reduce_only: false,
        };
        engine.submit_orders((0..30).map(mk).collect()).await.unwrap();
        let v = ask(&mut engine, false).await;
        let n = v["count"].as_u64().unwrap();
        assert!(n >= 10, "burst overflow must be recorded as vetoes, got {n}");
        let first = &v["vetoes"][0];
        assert_eq!(first["symbol"], "XRPUSDT");
        assert!(first["reason"].as_str().unwrap().contains("orders"), "{first}");
        assert!(first["ts_ms"].as_i64().unwrap() > 0);
    }

    #[tokio::test]
    async fn test_veto_history_is_bounded() {
        let routing = RoutingCache::new("/tmp/test_engine_veto_cap.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let req = OrderRequest {
            symbol: "XRPUSDT".into(), side: OrderSide::Buy, order_type: OrderTypeReq::Market,
            price: None, quantity: 1.0, time_in_force: None, client_order_id: None, reduce_only: false,
        };
        for _ in 0..(VETO_HISTORY + 25) { engine.record_veto(&req, None, "test"); }
        assert_eq!(engine.vetoes.len(), VETO_HISTORY);
        assert_eq!(ask(&mut engine, false).await["vetoes"][0]["source"], "api/signal");
    }

    #[tokio::test]
    async fn test_book_check_ok_on_clean_book_and_flags_orphan() {
        let routing = RoutingCache::new("/tmp/test_engine_bookcheck.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        engine.order_books.insert("XRP-USDT".into(), OrderBook {
            symbol: "XRP-USDT".into(), bids: vec![(0.94, 1.0)], asks: vec![(0.94, 1.0)], timestamp: 0 });
        engine.connector = Arc::new(crate::connector::paper::PaperTradeConnector::new(
            HashMap::from([("USDT".to_string(), 100_000.0)])));
        let clean = ask(&mut engine, true).await;
        assert_eq!(clean["ok"], true, "{clean}");
        // the 27 Nov state: all cash spent on XRP no strategy owns
        engine.connector = Arc::new(crate::connector::paper::PaperTradeConnector::new(
            HashMap::from([("USDT".to_string(), 0.0), ("XRP".to_string(), 103_455.0)])));
        let bad = ask(&mut engine, true).await;
        assert_eq!(bad["ok"], false);
        let msgs = bad["findings"].to_string();
        assert!(msgs.contains("untracked") && msgs.contains("of equity"), "{msgs}");
        assert_eq!(bad["assets"][0]["asset"], "XRP");
    }

    #[tokio::test]
    async fn reduce_only_buy_is_rejected_on_spot() {
        let routing = RoutingCache::new("/tmp/test_engine_ro_buy.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let mut req = test_order("BNBUSDT", true);
        req.side = OrderSide::Buy;
        let err = engine.pre_trade_check(&req, None).await.unwrap_err();
        assert!(err.contains("reduce-only BUY"), "{err}");
    }

    #[tokio::test]
    async fn entries_are_vetoed_on_a_stale_book() {
        let routing = RoutingCache::new("/tmp/test_engine_stale.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        let mut book = test_book("BNB-USDT", 580.0);
        book.timestamp = chrono::Utc::now().timestamp_millis() - 60_000;
        engine.order_books.insert("BNB-USDT".into(), book);
        let err = engine.pre_trade_check(&test_order("BNBUSDT", false), None).await.unwrap_err();
        assert!(err.contains("stale"), "{err}");
        // exits still go through
        assert!(engine.pre_trade_check(&test_order("BNBUSDT", true), None).await.is_ok());
    }

    #[tokio::test]
    async fn vetoed_strategy_order_is_reported_dropped_and_ledgered() {
        let dir = tempfile::tempdir().unwrap();
        let routing = RoutingCache::new("/tmp/test_engine_drop.json", 0);
        let mut engine = minimal_engine(vec![], routing);
        engine.ledger_path = dir.path().join("ledger.jsonl");
        engine.connector = Arc::new(crate::connector::paper::PaperTradeConnector::new(HashMap::new()));
        // unfunded buy → pre-trade veto
        let mut req = test_order("BNBUSDT", false);
        req.client_order_id = Some("owner:0#grid_BNB-USDT_buy_0".into());
        engine.placed_orders.insert("owner:0#grid_BNB-USDT_buy_0".into(), ("BNBUSDT".into(), "x".into()));
        engine.submit_orders(vec![req]).await.unwrap();
        assert!(!engine.placed_orders.contains_key("owner:0#grid_BNB-USDT_buy_0"));
        let ledger = std::fs::read_to_string(dir.path().join("ledger.jsonl")).unwrap();
        assert!(ledger.contains("\"event\":\"vetoed\"") && ledger.contains("\"event\":\"dropped\""), "{ledger}");
    }

    #[tokio::test]
    async fn orders_are_rounded_to_exchange_rules() {
        let routing = RoutingCache::new("/tmp/test_engine_round.json", 0);
        let engine = minimal_engine(vec![], routing);
        let pc = engine.config.pairs.values().find(|p| p.symbol == "BNB-USDT").expect("BNB-USDT in config").clone();
        let mut buy = test_order("BNBUSDT", false);
        buy.quantity = 1.23456789;
        buy.price = Some(500.0 + pc.tick_size * 0.7);
        engine.normalize_order(&mut buy).unwrap();
        let steps = buy.quantity / pc.step_size;
        assert!((steps - steps.round()).abs() < 1e-6 && buy.quantity <= 1.23456789, "qty on the step grid, rounded down");
        assert!(buy.price.unwrap() <= 500.0 + pc.tick_size * 0.7 && buy.price.unwrap() >= 500.0 - 1e-9, "buy price rounded down to a tick");
        let mut sell = test_order("BNBUSDT", true);
        sell.price = Some(500.0 + pc.tick_size * 0.3);
        engine.normalize_order(&mut sell).unwrap();
        assert!((sell.price.unwrap() - (500.0 + pc.tick_size)).abs() < 1e-9, "sell price rounded up to a tick");
    }

    #[tokio::test]
    async fn tiny_orders_are_rejected() {
        let routing = RoutingCache::new("/tmp/test_engine_tiny.json", 0);
        let engine = minimal_engine(vec![], routing);
        let mut dust = test_order("BNBUSDT", false);
        dust.quantity = 0.005; // ~$2.50 at $500
        let err = engine.normalize_order(&mut dust).unwrap_err();
        assert!(err.contains("minimum"), "{err}");
    }
}
