//! Replay driver: feed a bar stream through a real production engine
//! (`GridStrategy`) wired to a `FillSim` (order → fill simulation) and a
//! `Portfolio` (inventory + realized PnL accounting). The engine runs
//! verbatim — we only build the `TickContext`, drive `on_tick` / `on_fill`,
//! and route its `OrderRequest`s through the `FillSim`.
//!
//! Loop ordering (no lookahead — `FillSim::evaluate` runs against the
//! decision bar before `on_tick` sees it, and `submit` only fills market
//! orders at the same bar's close while limit/stop orders rest for future
//! bars):
//!   for each bar:
//!     1. `fill_sim.evaluate(bar)` → for each fill:
//!          a. `strategy.on_fill(fill)` → returns reactive `OrderRequest`s
//!          b. `port.apply_fill(fill)`
//!          c. submit reactive orders through `fill_sim.submit(.., bar, ..)`
//!             (resting for our engines; Market would same-bar fill — guarded
//!             by a `debug_assert!` since no engine returns Market today)
//!     2. build `TickContext` (recent_bars window, regime=None, replay flag)
//!        and call `strategy.on_tick(ctx)` → new orders
//!     3. `fill_sim.submit(new_orders, bar)` → market fills now; limit/stop rest
//!        for each immediate fill: same a/b/c capture-and-submit as step 1
//!     4. `fill_sim.cancel(strategy.pending_cancels())`
//!     5. record equity at `bar.close`
//!
//! `on_fill`'s returned orders are SUBMITTED (not discarded) at both sites.
//! This matters for Swing: its `on_fill` returns resting TP1 (LimitMaker) and
//! hard-stop (StopMarket) orders on entry-fill, and a runner-stop replacement
//! on TP1-fill — `on_tick` does NOT re-emit these. Grid/Trend/MR return empty
//! from `on_fill` today, so the extra `submit` call is a no-op for them. The
//! `debug_assert!` at each site guards against a future engine returning a
//! Market order from `on_fill` (which would same-bar fill and could cascade).
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::capital::CapitalManager;
use crate::config::GridConfig;
use crate::connector::types::{Fill, OrderBook, OrderRequest};
use crate::models::order::OrderSide;
use crate::models::bar::Bar;
use crate::notifications::TelegramBot;
use crate::strategy::grid::GridStrategy;
use crate::strategy::{MarketRegime, Strategy, TickContext};

use super::fills::FillSim;
use super::perp::HistoricalPerpSource;
use super::portfolio::{Portfolio, Trade};

/// Which production engine to drive in the replay loop. Grid is Phase-1;
/// Trend added in Task 3; Swing added in Task 4; MeanReversion added in Task 5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    Grid,
    Trend,
}

impl EngineKind {
    /// CapitalManager budget key — matches what each engine's `Strategy::name`
    /// returns AND the keys configured for `with_budgets`. Centralized here so
    /// `build_capital` doesn't depend on each strategy's `name()` impl.
    pub fn budget_key(self) -> &'static str {
        match self {
            EngineKind::Grid => "grid",
            EngineKind::Trend => "trend",
        }
    }
}

#[derive(Deserialize)]
struct RegimeEntry {
    ts: i64,
    regime: i32,
    confidence: f64,
}

fn norm_pair(p: &str) -> String {
    p.to_uppercase().replace('-', "")
}

/// Normalize a Unix timestamp to milliseconds. Binance's data products are
/// inconsistent: the public REST API and older binance.vision CSVs use
/// milliseconds, while newer (2026+) binance.vision daily CSVs use microseconds.
/// Any plausible timestamp (year < 5000) is < 1e14 in ms, so anything larger is
/// treated as microseconds and divided by 1000.
fn to_ms(ts: i64) -> i64 {
    const MS_CEILING: i64 = 100_000_000_000_000; // 1e14
    if ts > MS_CEILING { ts / 1000 } else { ts }
}

/// Replay regime labels older than this are treated as missing (live: cache TTL).
pub const MAX_LABEL_AGE_MS: i64 = 2 * 3_600_000;

/// Per-pair regime label timeline for replay injection. Pairs normalize by
/// uppercasing and stripping '-', so "ETHUSDT" (backtest symbol) and
/// "ETH-USDT" (regime-pusher key) resolve to the same timeline.
#[derive(Debug, Clone, Default)]
pub struct RegimeTimeline {
    map: HashMap<String, Vec<(i64, i32, f64)>>, // pair -> sorted (ts_ms, regime, confidence)
}

impl RegimeTimeline {
    pub fn from_json_str(s: &str) -> anyhow::Result<Self> {
        let raw: HashMap<String, Vec<RegimeEntry>> = serde_json::from_str(s)?;
        let mut map = HashMap::new();
        for (pair, mut entries) in raw {
            entries.sort_by_key(|e| e.ts);
            let v: Vec<(i64, i32, f64)> = entries
                .into_iter()
                .map(|e| (to_ms(e.ts), e.regime, e.confidence))
                .collect();
            map.insert(norm_pair(&pair), v);
        }
        Ok(Self { map })
    }

    pub fn from_json_file(path: &std::path::Path) -> anyhow::Result<Self> {
        let s = std::fs::read_to_string(path)?;
        Self::from_json_str(&s)
    }

    /// Most-recent label with ts ≤ ts_ms (regime persists until updated, like
    /// the live cache TTL). Returns None if no label is at-or-before ts_ms.
    /// `ts_ms` may be in microseconds (newer binance.vision CSVs); it is
    /// normalized to ms internally.
    pub fn get(&self, pair: &str, ts_ms: i64) -> Option<(i32, f64)> {
        let q = to_ms(ts_ms);
        let v = self.map.get(&norm_pair(pair))?;
        v.iter()
            .rev()
            .find(|(t, _, _)| *t <= q)
            // Live labels expire (regime cache TTL) and the engine falls back to
            // the technical gates; hourly replay labels expire after 2 h so a
            // gap in the label history ungates the same way instead of keeping
            // the last label forever.
            .filter(|(t, _, _)| q - *t <= MAX_LABEL_AGE_MS)
            .map(|(_, r, c)| (*r, *c))
    }

    /// Map a raw int label to MarketRegime (0=Ranging, 1=Trending, else Danger).
    pub fn to_market_regime(label: Option<(i32, f64)>) -> (Option<MarketRegime>, f64) {
        match label {
            Some((0, c)) => (Some(MarketRegime::Ranging), c),
            Some((1, c)) => (Some(MarketRegime::Trending), c),
            Some((_, c)) => (Some(MarketRegime::Danger), c),
            None => (None, 0.0),
        }
    }
}

/// Replay configuration. `start` / `end` are intentionally absent: this is
/// the bar-fed entry point (`run_grid_on_bars` / `run_engine_on_bars`); a
/// future wrapper can own date-range → bars loading and call into these.
///
/// `engine` selects which production strategy to drive; `bar_hours` is the
/// bar interval in hours (used for Sharpe annualization downstream). Per-
/// engine configs: `grid` (Phase 1) + `trend`/`perp_bars`/`funding_rate`
/// (Task 3) + `swing` (Task 4). MR fields append in Task 5.
/// `Clone` so Phase 4's `sweep_is` can clone `rc` per grid point, apply the
/// override, and run that variant on the IS slice without mutating the caller's
/// template. All fields are already `Clone` (configs, `Bar`, `EngineKind`,
/// primitives) — this derive is a capability addition, not a logic change.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    pub symbol: String,
    pub init_cash: f64,
    pub warmup_bars: usize,
    pub bar_hours: f64,
    pub engine: EngineKind,
    pub grid: GridConfig,
    pub tick_size: f64,
    pub step_size: f64,
    pub taker_fee_bps: f64,
    pub maker_fee_bps: f64,
    pub slippage_bps: f64,
    /// Trend dispatch inputs. `trend` is the production `TrendConfig`
    /// (cloned from AppConfig for replay). `perp_bars`/`funding_rate`
    /// construct the `HistoricalPerpSource` used for short-side MTM and
    /// funding accrual when `trend.trade_shorts == true`; both `None` for
    /// the long-only leg.
    pub trend: crate::config::TrendConfig,
    pub perp_bars: Option<Vec<Bar>>,
    pub funding_rate: Option<f64>,
    /// Swing dispatch input: production `SwingConfig` (cloned from AppConfig).
    /// `tick_size`/`step_size` are injected from `ReplayConfig` before
    /// construction (mirrors main.rs:151-153). Swing is long-only, so no
    /// perp is needed — the signed Portfolio (Task 2) handles it directly.
    pub swing: Option<crate::config::SwingConfig>,
    /// MeanReversion dispatch input: production `MeanReversionConfig` (cloned
    /// from AppConfig). MR is long-only (buy flush / sell revert) and its
    /// `on_fill` returns empty (exits decided in `on_tick`), so the run_loop
    /// `on_fill`-chaining fix (Task 4) is a no-op for it. No perp needed.
    pub mean_reversion: crate::config::MeanReversionConfig,
    /// Optional ML regime timeline. When set, each bar's TickContext gets the
    /// regime label active at bar.timestamp (most-recent at-or-before). None
    /// → regime=None (current back-compat behavior).
    pub regime: Option<RegimeTimeline>,
    /// risk.max_base_exposure_pct from config (0 = no exposure cap). The replay
    /// applies the same pre-trade checks as the live engine.
    pub max_exposure_pct: f64,
}

#[derive(Debug)]
pub struct RunResult {
    pub equity_curve: Vec<(i64, f64)>,
    pub trades: Vec<Trade>,
    pub realized: f64,
    pub final_equity: f64,
    pub hodl_return_pct: f64,
}

/// Drive `GridStrategy` over a pre-loaded bar stream. Phase-1 entry point,
/// kept as a thin wrapper so existing callers/tests compile unchanged.
pub async fn run_grid_on_bars(rc: &ReplayConfig, bars: Vec<Bar>) -> anyhow::Result<RunResult> {
    run_engine_on_bars(EngineKind::Grid, rc, bars).await
}

/// Engine-agnostic dispatcher: construct the strategy + state for `kind`,
/// then hand off to `run_loop`. Construction (TempDir, set_var, strategy
/// ctor) happens here. `run_loop` itself returns `anyhow::Result<RunResult>`:
/// unlike Phase 1 (grid-only, which never errors), Trend/Swing/MR can return
/// `Err` from `on_tick`/`on_fill` (disk writes, indicator paths) — those
/// propagate as `anyhow::Error` so callers see a real error instead of a panic.
pub async fn run_engine_on_bars(
    kind: EngineKind,
    rc: &ReplayConfig,
    bars: Vec<Bar>,
) -> anyhow::Result<RunResult> {
    // Isolate state files (orders.json / inventory) in a temp dir — NEVER
    // "data", which is the production live directory.
    let tmp = tempfile::TempDir::new()?;

    // Route trade_journal::log_unified away from the live data/trades.db
    // (the production source-of-truth) into this run's isolated tempdir. Must
    // be set before the first on_fill, which lazily initializes the journal's
    // OnceLock-connected DB path. NOTE: set_var is process-global — safe here
    // because the backtest binary is single-purpose (no other engine runs in
    // this process). See task-6 critical-fix note.
    std::env::set_var("TRADES_JOURNAL_PATH", tmp.path().join("trades.db"));

    let capital = build_capital(rc);
    let mut sim = FillSim::new(rc.taker_fee_bps, rc.maker_fee_bps, rc.slippage_bps);
    let mut port = Portfolio::new(rc.init_cash, rc.init_cash);

    match kind {
        EngineKind::Grid => {
            let mut grid = GridStrategy::new_with_state_dir(
                &rc.symbol,
                &rc.grid,
                rc.tick_size,
                rc.step_size,
                tmp.path().to_str().unwrap(),
                TelegramBot::disabled(),
            );
            Ok(run_loop(
                &mut grid,
                &mut sim,
                &mut port,
                &capital,
                &bars,
                rc.warmup_bars,
                rc.bar_hours,
                None,
                rc.regime.as_ref(),
                rc.max_exposure_pct,
            )
            .await?)
        }
        EngineKind::Trend => {
            let mut trend = crate::strategy::trend::TrendStrategy::new_with_state_dir(
                &rc.symbol,
                &rc.trend,
                TelegramBot::disabled(),
                tmp.path().to_str().unwrap(),
            );
            // Attach a `HistoricalPerpSource` iff shorts are enabled — the
            // trend engine uses it for short-side MTM (`perp_mark`) and
            // funding accrual. Long-only legs skip perp entirely. The same
            // `Arc` is handed to both `with_perp` (as `Arc<dyn PerpPriceSource>`)
            // and `run_loop` (as `Option<&HistoricalPerpSource>` via
            // `as_deref`) so `set_clock(bar.timestamp)` can drive it each bar.
            let perp = if rc.trend.trade_shorts {
                let p = std::sync::Arc::new(crate::backtest::perp::HistoricalPerpSource::from_bars(
                    rc.perp_bars.clone().unwrap_or_default(),
                    rc.funding_rate,
                ));
                trend = trend.with_perp(p.clone());
                Some(p)
            } else {
                None
            };
            Ok(run_loop(
                &mut trend,
                &mut sim,
                &mut port,
                &capital,
                &bars,
                rc.warmup_bars,
                rc.bar_hours,
                perp.as_deref(),
                rc.regime.as_ref(),
                rc.max_exposure_pct,
            )
            .await?)
        }
    }
}

/// Build the `CapitalManager` with the per-engine budget cap keyed off
/// `EngineKind::budget_key`. Live uses budget caps to keep any single
/// strategy from monopolizing the pool; replay must do the same so multi-
/// engine Phase-2 caps behave like live.
fn build_capital(rc: &ReplayConfig) -> CapitalManager {
    CapitalManager::new(20.0).with_budgets({
        let mut b = std::collections::BTreeMap::new();
        b.insert(rc.engine.budget_key().to_string(), rc.init_cash);
        b
    })
}

/// The engine-agnostic bar loop extracted from the Phase-1 grid-only
/// `run_grid_on_bars`. Identical ordering to Phase 1 (no lookahead):
///   for each bar:
///     1. `fill_sim.evaluate(bar)` → for each fill:
///          `on_fill` (capture returned orders) + `port.apply_fill`, then
///          `fill_sim.submit(returned_orders, bar)` so they enter the resting
///          book (or same-bar fill if Market — `debug_assert!` guards this).
///     2. build `TickContext` (recent_bars window, regime=None, replay flag)
///        and call `on_tick(ctx)` → new orders
///     3. `fill_sim.submit(new_orders, bar)` → market fills now; limit/stop rest
///        for each immediate fill: same capture-and-submit as step 1.
///     4. `fill_sim.cancel(pending_cancels())`
///     5. record equity at `bar.close`
///
/// Two additions over Phase 1, both BEFORE `on_tick` (so the engine sees them
/// this bar): `perp.set_clock(bar.timestamp)` advances the perp harness clock
/// (needed for trend-short MTM/funding; grid passes `None`), and
/// `capital.set_deployed({name → port.deployed(bar.close)})` mirrors live's
/// per-tick deployment push so CapitalManager budget caps behave correctly.
///
/// `on_fill`'s returned orders are wired back through `fill_sim.submit` (not
/// discarded). Swing's `on_fill` returns resting TP1/stop orders that
/// `on_tick` does NOT re-emit — submitting them here is the only way they
/// reach the resting book. Grid/Trend/MR return empty, so this is a no-op for
/// them.
/// The bar's price path as (price, timestamp ms): open, then the extreme the
/// bar most likely visited first (low for an up bar, high for a down bar),
/// then the other extreme, then close.
pub(crate) fn bar_path(bar: &Bar) -> [(f64, i64); 4] {
    let t = bar.timestamp;
    let (first, second) = if bar.close >= bar.open { (bar.low, bar.high) } else { (bar.high, bar.low) };
    [(bar.open, t), (first, t + 15 * 60_000), (second, t + 30 * 60_000), (bar.close, t + 59 * 60_000)]
}

/// Apply fills: spot clamp, tell the strategy, book in the portfolio, and
/// submit any reactive orders the strategy returns. A sell clamped to nothing
/// is reported dropped (live: "NAKED SELL rejected").
async fn apply_fills(
    strategy: &mut dyn Strategy, sim: &mut FillSim, port: &mut Portfolio,
    fills: &mut Vec<Fill>, spot_only: bool, px: f64, ts: i64,
) -> anyhow::Result<()> {
    let mut reactive_orders = Vec::new();
    for f in fills.drain(..) {
        let cid = f.client_order_id.clone();
        let Some(f) = spot_clamp(f, port.inventory_qty, spot_only) else {
            if let Some(c) = cid { strategy.on_order_dropped(&c); }
            continue;
        };
        reactive_orders.extend(strategy.on_fill(&f).await?);
        port.apply_fill(&f);
    }
    if !reactive_orders.is_empty() {
        let mut immediate = Vec::new();
        sim.submit_at(reactive_orders, px, ts, &mut immediate);
        // No engine returns Market from on_fill today; refuse a same-tick cascade.
        debug_assert!(immediate.is_empty(), "on_fill returned a Market order — same-tick cascade not supported");
    }
    Ok(())
}

/// The live engine's pre-trade checks, applied in the replay: order validity,
/// limit price band, and for buys the cash and exposure limits (counting buys
/// still resting). Exits (reduce-only) only get the validity check.
pub(crate) fn replay_pre_trade(
    req: &OrderRequest, mid: f64, port: &Portfolio, sim: &FillSim,
    guard: &crate::risk::PositionGuard, limits: &crate::risk::pre_trade::PreTradeLimits,
) -> Result<(), String> {
    crate::connector::paper::validate_order(req).map_err(|e| e.to_string())?;
    if req.reduce_only {
        return Ok(());
    }
    crate::risk::pre_trade::check_price_band(req, Some(mid), limits)?;
    if req.side == OrderSide::Buy {
        let px = req.price.filter(|p| *p > 0.0).unwrap_or(mid);
        let (rest_qty, rest_notional) = sim.resting_buys();
        let cash = port.cash - rest_notional;
        let held = port.inventory_qty.max(0.0);
        let equity = port.equity(mid);
        if !guard.can_place_order(held + rest_qty, px, cash, req.quantity * px, equity) {
            return Err("exposure/cash limit".into());
        }
    }
    Ok(())
}

/// Spot-book rule applied to every replay fill: a SELL can't exceed the base
/// held. Returns the (possibly reduced) fill, or None when nothing is held.
/// Buys and non-spot runs pass through unchanged. Fee scales with quantity.
pub(crate) fn spot_clamp(f: Fill, inventory_qty: f64, spot_only: bool) -> Option<Fill> {
    if !spot_only || f.side != OrderSide::Sell {
        return Some(f);
    }
    let held = inventory_qty.max(0.0);
    if held <= 1e-12 {
        return None;
    }
    if f.quantity <= held {
        return Some(f);
    }
    let scale = held / f.quantity;
    Some(Fill { quantity: held, fee: f.fee * scale, ..f })
}

pub async fn run_loop(
    strategy: &mut dyn Strategy,
    sim: &mut FillSim,
    port: &mut Portfolio,
    capital: &CapitalManager,
    bars: &[Bar],
    warmup_bars: usize,
    _bar_hours: f64,
    perp: Option<&HistoricalPerpSource>,
    regime: Option<&RegimeTimeline>,
    max_exposure_pct: f64,
) -> anyhow::Result<RunResult> {
    let mut equity_curve = Vec::with_capacity(bars.len());
    let mut fills_buf = Vec::new();
    // Spot unless a perp source is attached (attached only for trend with
    // trade_shorts). On spot, a sell can only fill up to the coins held — the
    // live paper exchange clamps ("sell clamped to held base") or rejects
    // ("NAKED SELL rejected"). Without this the replay let grid sells open
    // SHORTS, which in the 2025-26 decline produced fictional profits.
    let spot_only = perp.is_none();
    let guard = crate::risk::PositionGuard::new(max_exposure_pct, 0.0, port.cash);
    let limits = crate::risk::pre_trade::PreTradeLimits::default();

    for (i, bar) in bars.iter().enumerate() {
        if let Some(p) = perp {
            p.set_clock(bar.timestamp);
        }
        let replay_tick = i < warmup_bars;
        // The bar as four prices in time order, like the live engine ticking on
        // book updates: open, then low/high in the order the bar's direction
        // implies, then close. Strategies tick at each point (stops/TPs can hit
        // intrabar), resting orders fill in the order the price reached them,
        // and a trend entry limit gets one chance at the next point (then its
        // own 60 s timeout cancels it, close to live).
        let path = bar_path(bar);
        for (k, (px, ts)) in path.iter().enumerate() {
            let (px, ts) = (*px, *ts);
            capital.sync_equity(port.equity(px), port.cash);
            capital.reset_tick_grants();
            let mut deployed = std::collections::BTreeMap::new();
            deployed.insert(strategy.name().to_string(), port.deployed(px));
            capital.set_deployed(deployed);

            // 1. Resting orders the price reached at this point.
            sim.evaluate_tick(px, k == 0, ts, &mut fills_buf);
            apply_fills(strategy, sim, port, &mut fills_buf, spot_only, px, ts).await?;

            // 2. The strategy decides at this price.
            let regime_label = regime.and_then(|t| t.get(symbol_of(strategy), ts));
            let ctx = build_ctx_at(symbol_of(strategy), px, ts, &bars[..i], capital, replay_tick, regime_label);
            let new_orders = strategy.on_tick(&ctx).await?;

            // 3. Same pre-trade checks as the live engine; vetoed orders are
            //    reported dropped so the strategy stops waiting for them.
            let mut accepted = Vec::with_capacity(new_orders.len());
            for req in new_orders {
                match replay_pre_trade(&req, px, port, sim, &guard, &limits) {
                    Ok(()) => accepted.push(req),
                    Err(_) => {
                        if let Some(c) = &req.client_order_id {
                            strategy.on_order_dropped(c);
                        }
                    }
                }
            }
            sim.submit_at(accepted, px, ts, &mut fills_buf);
            apply_fills(strategy, sim, port, &mut fills_buf, spot_only, px, ts).await?;

            // 4. Cancels requested by the strategy this tick.
            sim.cancel(&strategy.pending_cancels());
        }

        // 5. Record equity at this bar's close.
        equity_curve.push((bar.timestamp, port.equity(bar.close)));
    }

    let first_close = bars.first().map(|b| b.close).filter(|p| *p > 0.0).unwrap_or(1.0);
    let last_close = bars.last().map(|b| b.close).filter(|p| *p > 0.0).unwrap_or(1.0);
    Ok(RunResult {
        equity_curve,
        trades: port.trades.clone(),
        realized: port.realized,
        final_equity: port.equity(last_close),
        hodl_return_pct: (last_close / first_close - 1.0) * 100.0,
    })
}

/// Helper: pull the trading pair out of a `dyn Strategy` for `build_ctx_from`.
/// (`GridStrategy::trading_pair()` returns the configured `pair`; we don't
/// have the original `rc.symbol` here without threading it through, and
/// threading it would couple the loop to per-engine symbol semantics. The
/// `TickContext.order_book.symbol` is the only consumer and grid compares
/// it against its own pair, so they match.)
fn symbol_of(strategy: &dyn Strategy) -> &str {
    strategy.trading_pair()
}

/// Construct the per-bar `TickContext`. `recent_bars` is the trailing window
/// of up to 200 prior bars (excluding the current bar — no lookahead).
/// `balances` carries a large fake USDT balance so the engine's internal
/// "do I have anything to spend" guards don't trip (real sizing flows through
/// `CapitalManager`). `regime=None` — replay does not synthesize ML regime.
///
/// Warmup gate: when `replay == true` (the bar index is in the warmup
/// window), we synthesize the `OrderBook` with **empty `bids` and `asks`** so
/// `mid_price()` returns `None`. This matters because `GridStrategy::on_tick`
/// ignores `ctx.replay` entirely — its only entry gate is
/// `evaluate_state_with_ml` which flips `GridState::Active`. Grid updates its
/// stateful indicators (ADX / Choppiness / ATR / SupportResistance) from
/// `recent_bars` *before* the `mid_price` None-check (grid.rs ~533-554), then
/// early-returns on `None` mid_price (grid.rs ~557-565) without ever calling
/// `evaluate_state_with_ml`. So warmup bars prime indicators but cannot arm
/// the grid → zero warmup trades, indicators warm by the time live bars
/// arrive. (Equivalent to a trend-style replay gate without needing the
/// strategy to read the flag.)
fn build_ctx_at(
    symbol: &str,
    price: f64,
    ts: i64,
    prior: &[Bar],
    capital: &CapitalManager,
    replay: bool,
    regime: Option<(i32, f64)>,
) -> TickContext {
    let at = Bar { timestamp: ts, open: price, high: price, low: price, close: price, volume: 0.0 };
    build_ctx_from(symbol, &at, prior, capital, replay, regime)
}

fn build_ctx_from(
    symbol: &str,
    bar: &Bar,
    prior: &[Bar],
    capital: &CapitalManager,
    replay: bool,
    regime: Option<(i32, f64)>,
) -> TickContext {
    let recent: Vec<Bar> = prior.iter().rev().take(200).cloned().rev().collect();
    let ob = if replay {
        // Empty book → mid_price() = None → grid early-returns after priming
        // indicators. Suppresses all warmup entries.
        OrderBook {
            symbol: symbol.into(),
            bids: vec![],
            asks: vec![],
            timestamp: bar.timestamp,
        }
    } else {
        OrderBook {
            symbol: symbol.into(),
            bids: vec![(bar.close * 0.9999, 1.0)],
            asks: vec![(bar.close * 1.0001, 1.0)],
            timestamp: bar.timestamp,
        }
    };
    let mut balances = HashMap::new();
    balances.insert("USDT".to_string(), 1e9);
    let (regime, regime_confidence) = RegimeTimeline::to_market_regime(regime);
    TickContext {
        order_book: ob,
        recent_bars: recent,
        balances,
        open_orders: vec![],
        regime,
        regime_confidence,
        regime_model_version: None,
        regime_artifact_sha256: None,
        regime_feature_contract_hash: None,
        regime_age_ms: None,
        router_mode: None,
        router_action: None,
        router_engine: None,
        router_size_mult: None,
        timestamp: bar.timestamp,
        capital: Some(capital.clone()),
        replay,
    }
}

#[cfg(test)]
mod regime_timeline_tests {
    use super::RegimeTimeline;

    #[test]
    fn get_returns_most_recent_label_at_or_before_ts() {
        // Pair keys normalize: "ETHUSDT" and "ETH-USDT" resolve to the same timeline.
        let json = r#"{"ETH-USDT": [
            {"ts": 1000, "regime": 1, "confidence": 0.6},
            {"ts": 2000, "regime": 0, "confidence": 0.8},
            {"ts": 3000, "regime": 0, "confidence": 0.7}
        ]}"#;
        let tl = RegimeTimeline::from_json_str(json).unwrap();
        // Before first label → None
        assert_eq!(tl.get("ETHUSDT", 999), None);
        // Exactly at a label → that label
        assert_eq!(tl.get("ETHUSDT", 2000), Some((0, 0.8)));
        // Between labels → most recent at-or-before
        assert_eq!(tl.get("ETH-USDT", 2500), Some((0, 0.8)));
        // After last label → last label (persists until updated, like live TTL)
        assert_eq!(tl.get("ETHUSDT", 9999), Some((0, 0.7)));
        // Unknown pair → None
        assert_eq!(tl.get("BTCUSDT", 2000), None);
    }

    #[test]
    fn empty_timeline_is_none() {
        let tl = RegimeTimeline::default();
        assert_eq!(tl.get("ETHUSDT", 1000), None);
    }

    #[test]
    fn microsecond_query_matches_millisecond_labels() {
        // Binance's newer (2026+) binance.vision CSVs emit open_time in microseconds
        // while the REST API emits milliseconds. Labels (ms) must still resolve for a
        // μs query at the same instant. 1_700_000_001_000 ms == 1_700_000_001_000_000 μs.
        let json = r#"{"ETH-USDT": [{"ts": 1700000001000, "regime": 0, "confidence": 0.8}]}"#;
        let tl = RegimeTimeline::from_json_str(json).unwrap();
        // μs query at ts = label ts × 1000 → must still find the label.
        assert_eq!(tl.get("ETHUSDT", 1_700_000_001_000_000), Some((0, 0.8)));
        // μs query before the label → None.
        assert_eq!(tl.get("ETHUSDT", 1_699_999_000_000_000), None);
    }
}

#[cfg(test)]
mod spot_clamp_tests {
    use super::*;

    fn sell(q: f64) -> Fill {
        Fill { fill_id: "f".into(), order_id: "o".into(), client_order_id: None, symbol: "ETHUSDT".into(),
               side: OrderSide::Sell, price: 100.0, quantity: q, fee: q * 0.02, timestamp: 0 }
    }

    #[test]
    fn spot_sell_with_nothing_held_is_dropped() {
        assert!(spot_clamp(sell(1.0), 0.0, true).is_none());
        assert!(spot_clamp(sell(1.0), -3.0, true).is_none());
    }

    #[test]
    fn spot_sell_is_clamped_to_holdings_and_fee_scales() {
        let f = spot_clamp(sell(4.0), 1.0, true).unwrap();
        assert_eq!(f.quantity, 1.0);
        assert!((f.fee - 0.02).abs() < 1e-12);
        assert_eq!(spot_clamp(sell(0.5), 1.0, true).unwrap().quantity, 0.5);
    }

    #[test]
    fn buys_and_short_enabled_runs_pass_through() {
        let mut b = sell(2.0);
        b.side = OrderSide::Buy;
        assert_eq!(spot_clamp(b, 0.0, true).unwrap().quantity, 2.0);
        assert_eq!(spot_clamp(sell(2.0), 0.0, false).unwrap().quantity, 2.0);
    }
}

#[cfg(test)]
mod realism_tests {
    use super::*;
    use crate::backtest::fills::FillSim;
    use crate::connector::types::{OrderRequest, OrderTypeReq};

    fn bar(o: f64, h: f64, l: f64, c: f64) -> Bar {
        Bar { timestamp: 1_000_000, open: o, high: h, low: l, close: c, volume: 1.0 }
    }

    #[test]
    fn up_bar_visits_low_before_high_and_down_bar_the_reverse() {
        let up = bar_path(&bar(100.0, 110.0, 95.0, 108.0));
        assert_eq!([up[0].0, up[1].0, up[2].0, up[3].0], [100.0, 95.0, 110.0, 108.0]);
        let down = bar_path(&bar(100.0, 104.0, 90.0, 92.0));
        assert_eq!([down[1].0, down[2].0], [104.0, 90.0]);
        assert!(up.windows(2).all(|w| w[0].1 < w[1].1), "timestamps increase along the path");
    }

    fn limit(side: OrderSide, price: f64, cid: &str) -> OrderRequest {
        OrderRequest { symbol: "X".into(), side, order_type: OrderTypeReq::Limit, price: Some(price),
            quantity: 1.0, time_in_force: None, client_order_id: Some(cid.into()), reduce_only: side == OrderSide::Sell }
    }

    #[test]
    fn down_bar_fills_the_sell_before_the_buy() {
        // Down bar: high first, then low. The sell at 104 fills before the buy at 91,
        // so (with nothing held) the spot clamp would drop it — no same-bar round trip.
        let mut sim = FillSim::new(0.0, 0.0, 0.0);
        let mut out = Vec::new();
        sim.submit_at(vec![limit(OrderSide::Buy, 91.0, "b"), limit(OrderSide::Sell, 104.0, "s")], 100.0, 0, &mut out);
        let mut order = Vec::new();
        for (k, (px, ts)) in bar_path(&bar(100.0, 105.0, 90.0, 92.0)).iter().enumerate() {
            sim.evaluate_tick(*px, k == 0, *ts, &mut out);
            order.extend(out.drain(..).map(|f| f.client_order_id.unwrap()));
        }
        assert_eq!(order, vec!["s".to_string(), "b".to_string()]);
    }

    #[test]
    fn stop_gapped_through_at_the_open_fills_at_the_open() {
        let mut sim = FillSim::new(0.0, 0.0, 0.0);
        let mut out = Vec::new();
        let stop = OrderRequest { symbol: "X".into(), side: OrderSide::Sell,
            order_type: OrderTypeReq::StopMarket { stop_price: 95.0 }, price: None, quantity: 1.0,
            time_in_force: None, client_order_id: None, reduce_only: true };
        sim.submit_at(vec![stop], 100.0, 0, &mut out);
        sim.evaluate_tick(90.0, true, 1, &mut out);
        assert_eq!(out[0].price, 90.0, "gap below the stop fills at the open, not the stop");
    }

    #[test]
    fn regime_labels_expire_after_two_hours() {
        let tl = RegimeTimeline::from_json_str(r#"{"ETHUSDT":[{"ts":0,"regime":2,"confidence":0.9}]}"#).unwrap();
        assert!(tl.get("ETH-USDT", MAX_LABEL_AGE_MS).is_some());
        assert!(tl.get("ETH-USDT", MAX_LABEL_AGE_MS + 1).is_none(), "stale label must ungate like live");
    }
}
