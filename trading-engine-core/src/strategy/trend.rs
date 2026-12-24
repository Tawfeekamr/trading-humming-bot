use crate::config::TrendConfig;
use crate::indicators::{Ema, Rsi, Atr, Adx, Choppiness, Macd, VolumeSma};
use crate::models::bar::Bar;
use crate::models::order::OrderSide;
use crate::strategy::{Strategy, TickContext, StrategyStatus, MarketRegime};

/// Anti-whipsaw guard. The regime-aware relaxation (looser RSI entry cap, wider
/// Chandelier trail) fires ONLY when ML is confidently trending AND there is real
/// trend strength (ADX ≥ 25). The ADX leg is what prevents a repeat of the
/// historical ETH −$1,243 whipsaw: a weak "trending" label in choppy conditions
/// (low ADX) never relaxes the gates, so trend won't pile into a fakeout.
fn strong_confirmed_trend(regime: Option<MarketRegime>, conf: f64, adx: f64) -> bool {
    matches!(regime, Some(MarketRegime::Trending)) && conf >= 0.85 && adx >= 25.0
}

/// Entry RSI cap. In a strong confirmed trend, allow buying into higher RSI
/// (chase ML-confirmed momentum) instead of waiting for the cooldown — which on
/// the DOGE pump meant entering the pullback that failed.
fn effective_rsi_long_max(base: f64, strong_trending: bool) -> f64 {
    if strong_trending { (base + 7.0).max(72.0) } else { base }
}

/// Chandelier trail multiplier. Widen in a strong confirmed trend so the trail
/// survives a normal pullback instead of whipsawing out before the move resumes.
fn effective_trailing_mult(base: f64, strong_trending: bool) -> f64 {
    if strong_trending { (base + 0.5).min(3.0) } else { base }
}
// Journal removed — trades go to the unified trades.db via log_unified.
use crate::connector::types::{OrderRequest, Fill, OrderTypeReq, TimeInForceReq};
use crate::notifications::TelegramBot;
use async_trait::async_trait;
use anyhow::Result;
use serde::{Serialize, Deserialize};
use std::fs;
use std::sync::Arc;
use tracing::{info, warn, debug};
use crate::connector::perp_price::PerpPriceSource;

/// Direction from EMA cross + price position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    Up,    // +1: EMA fast > slow AND close > slow
    Down,  // -1: EMA fast < slow AND close < slow
    Flat,  //  0: mixed signals
}

/// Weighted signal scores (0–9 total).
/// ADX(0-3) + CHOP(0-2) + VOL(0-2) + MACD(0-1) + RSI(0-1) = max 9.
#[derive(Debug, Clone, Copy, Default)]
pub struct SignalScores {
    pub adx: u8,
    pub chop: u8,
    pub volume: u8,
    pub macd: u8,
    pub rsi: u8,
    pub total: u8,
}

/// Take-profit level with close percentage
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TpLevel {
    pub price: f64,
    pub close_pct: f64,
    pub filled: bool,
}

/// An exit booked at decision time whose order has not filled yet (Dec 2026
/// audit D5/D8). Each exit order carries its own client id, so its fill can
/// correct exactly this booking (price + real fee, persisted to trades.db) and
/// a dropped/rejected exit can be undone (booking reversed, position restored).
#[derive(Debug, Clone)]
struct PendingExit {
    cid: String,
    close_side: OrderSide,
    qty_total: f64,
    qty_open: f64,
    /// Price the exit was booked at (decision-time mid).
    px: f64,
    /// Fee rate used for the booked exit-fee estimate.
    fee_rate: f64,
    /// P&L booked into realized_pnl / trades.db at decision time.
    booked_pnl: f64,
    /// trades.db row for this exit (None if the journal was unavailable).
    row_id: Option<i64>,
    /// Σ fill price × qty so far (actual average exit price).
    fill_value: f64,
    /// The position as it was before this exit, to restore if it never fills.
    restore: TrendPosition,
}

/// A trend position with direction-aware trailing stop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendPosition {
    pub side: OrderSide,
    pub entry_price: f64,
    pub stop_loss: f64,
    pub quantity: f64,
    pub remaining_qty: f64,
    pub trailing_stop: Option<f64>,
    pub highest_since_entry: f64,
    pub lowest_since_entry: f64,
    pub tp_levels: Vec<TpLevel>,
    /// Unix-seconds timestamp of the opening fill (serde default keeps old state files loadable).
    #[serde(default)]
    pub entry_time: i64,
    /// True when the position was just loaded from disk. The first on_tick after
    /// load reconciles overdue TPs without firing a catch-up exit burst.
    #[serde(default)]
    pub restored: bool,
    /// Unix-milliseconds of the last funding accrual for this short. serde
    /// default 0 so old state files load; the first accrual fires after one
    /// full 8h interval.
    #[serde(default)]
    pub last_funding_time: i64,
    /// Entry fee per unit (from the entry fill) — charged to each exit slice.
    #[serde(default)]
    pub entry_fee_per_unit: f64,
    /// Fee as a fraction of notional on the entry fill; used to estimate the
    /// exit fee when the exit is booked (corrected when the exit fills).
    #[serde(default)]
    pub fee_rate: f64,
}

impl TrendPosition {
    pub fn calculate_tp_levels(entry_price: f64, stop_loss: f64, _risk_reward_ratio: f64, _runner_pct: f64, side: OrderSide) -> Vec<TpLevel> {
        // Signed per-unit risk, always positive in the trade's profit direction:
        // long → stop below entry (entry−stop > 0); short → stop above (stop−entry > 0).
        let risk = match side {
            OrderSide::Buy => entry_price - stop_loss,
            OrderSide::Sell => stop_loss - entry_price,
        }.max(0.0);
        // Profit lies in the trade's direction: above entry for longs, below for shorts.
        let sign = match side { OrderSide::Buy => 1.0, OrderSide::Sell => -1.0 };
        vec![
            TpLevel { price: entry_price + sign * risk * 1.0, close_pct: 0.33, filled: false },
            TpLevel { price: entry_price + sign * risk * 1.5, close_pct: 0.50, filled: false },
        ]
    }
}

/// Persisted state for trend strategy (position + PnL tracking).
#[derive(Serialize, Deserialize)]
struct TrendPositionState {
    position: TrendPosition,
    realized_pnl: f64,
    /// Quantity deducted when a reactive reduce-only order was emitted but its
    /// matching fill has not arrived yet. Defaults to zero for old state files.
    #[serde(default)]
    pending_exit_qty: f64,
    /// Original per-unit stop distance, retained after breakeven promotion.
    #[serde(default)]
    initial_risk: f64,
    /// Entry-time regime snapshot; absent in old state files.
    #[serde(default)]
    regime_attribution: Option<crate::strategy::trade_journal::RegimeAttribution>,
}

#[derive(Default, Clone)]
struct TrendNoTradeCounters {
    warmup: u64,
    no_quote: u64,
    replay: u64,
    suppressed: u64,
    regime: u64,
    direction: u64,
    adx: u64,
    score: u64,
    capital: u64,
    positions: u64,
    cooldown: u64,
}

/// How long an entry order may rest unfilled before trend cancels it and
/// may re-evaluate. Paper fills are held 5 s after any fill on the symbol.
const PENDING_ENTRY_TIMEOUT_MS: i64 = 60_000;

pub struct TrendStrategy {
    pair: String,
    config: TrendConfig,
    /// Directory for the open-position file (live: "data").
    state_dir: String,
    // Direction indicators
    ema_fast: Ema,
    ema_slow: Ema,
    // Gate indicators
    adx: Adx,
    choppiness: Choppiness,
    // Confirmation indicators
    macd: Macd,
    volume_sma: VolumeSma,
    rsi: Rsi,
    // Exit indicator
    atr: Atr,
    // State
    position: Option<TrendPosition>,
    /// Side of the entry order currently outstanding (None when none). on_fill
    /// consumes this to distinguish an opening fill from a closing one — the Fill
    /// struct carries no reduce_only, so this is the only signal available.
    /// `pub` so tests can inject an entry intent before calling on_fill directly.
    pub pending_entry: Option<OrderSide>,
    /// Client id of the outstanding entry order ("trend_<pair>_entry_<n>"). Entry
    /// fills are recognised by this tag, so an exit fill can never be mistaken
    /// for an entry (or vice versa) while an entry is waiting.
    pending_entry_cid: Option<String>,
    /// When the outstanding entry was placed (ms) — drives the stale-entry timeout.
    pending_entry_since_ms: i64,
    /// Notional of the outstanding entry, counted in deployed_capital so the
    /// capital manager sees money committed to a resting order.
    pending_entry_notional: f64,
    /// Monotonic counter for entry client ids.
    entry_seq: u64,
    /// Exit P&L is booked when the exit is decided (net of estimated fees).
    /// These track exits still awaiting their fill so on_fill can correct the
    /// booked P&L to the real fill price and fee.
    /// Exits booked but not yet filled, oldest first (see PendingExit).
    pending_exits: std::collections::VecDeque<PendingExit>,
    /// Sequence for exit client ids (trend_<pair>_exit_<n>).
    exit_seq: u64,
    /// Last content written to the position file ("" = file removed), so an
    /// unchanged position is not rewritten on every tick (audit D10).
    last_saved_position: parking_lot::Mutex<Option<String>>,
    /// Client ids to cancel on the next engine cycle (stale entries).
    cancel_queue: Vec<String>,
    /// Snapshot captured when the current entry intent was emitted.
    entry_attribution: Option<crate::strategy::trade_journal::RegimeAttribution>,
    /// Quantity already deducted optimistically by reactive exit handling.
    /// Matching reduce-only fills consume this balance instead of deducting a
    /// second time in on_fill.
    pending_exit_qty: f64,
    /// Original per-unit stop distance used to backfill migrated target levels.
    position_initial_risk: f64,
    /// Timestamp of the last bar fed to the indicators (see GridStrategy):
    /// detecting new bars by window length froze every indicator once the
    /// caller's fixed-size window (live 500, replay 200) was full.
    last_bar_ts: Option<i64>,
    // Capital tracking
    initial_capital: f64,
    realized_pnl: f64,
    /// Last live order-book price seen by on_tick. status() uses this (not the
    /// lagging ema_fast) to compute direction + unrealized MTM, so "Ready" only
    /// shows when an entry would actually fire (price must be > ema_slow).
    last_price: f64,
    telegram: TelegramBot,
    /// Optional perp price source. When set, open SHORT positions are marked /
    /// triggered / exited against the perpetual mark instead of the spot mid.
    /// Longs and no-position ticks always use the spot mid.
    perp: Option<Arc<dyn PerpPriceSource>>,
    /// Entry-suppression flag — set by `set_paused(true)` (C1) and by
    /// `force_flat()` (C2). Stops NEW entries but lets exits/order-management
    /// (TP/SL/trailing/funding) keep running so a paused engine can still
    /// unwind. Cleared by `set_paused(false)` from `tick_strategies` when this
    /// engine becomes the active routing target on a non-flat decision.
    entries_suppressed: bool,
    /// Force-close trigger — set ONLY by `force_flat()` (C2). When true, the
    /// next on_tick closes any open position at market (gap-safe reduce-only)
    /// before funding/trailing/TP run. `set_paused(true)` does NOT set this:
    /// a routing-layer pause suppresses new entries but lets open positions be
    /// managed (trailing ratchet, breakeven, TP ladder, funding accrual).
    /// Splitting the two flags fixes the regression where `set_paused(true)`
    /// force-closed open positions on every engine switch.
    force_close_pending: bool,
    no_trade: TrendNoTradeCounters,
    /// Bar timestamp at the last stop-out (initial, breakeven or trailing stop).
    /// No new entry until a LATER bar has closed: the entry conditions are
    /// often still true on the tick after a trail fires, and an immediate
    /// re-buy undid the trail with a fresh, wider stop and paid fees every
    /// cycle (Dec 2026 audit D2). In-memory only.
    stop_exit_bar_ts: Option<i64>,
    /// Shared across all pairs' trend instances: which pairs currently hold a
    /// trend slot (open position or entry order pending). Enforces
    /// `config.max_positions`. None = no cross-pair limit.
    position_registry: Option<Arc<parking_lot::Mutex<std::collections::HashSet<String>>>>,
}

impl TrendStrategy {
    pub fn new(pair: &str, config: &TrendConfig, telegram: TelegramBot) -> Self {
        Self::new_with_state_dir(pair, config, telegram, "data")
    }

    /// Like `new`, but the open-position file lives in `state_dir`. The replay
    /// uses a temp dir per run: with the fixed `data/` path, validation and
    /// sweep runs in one process inherited each other's open positions.
    pub fn new_with_state_dir(pair: &str, config: &TrendConfig, telegram: TelegramBot, state_dir: &str) -> Self {
        let capital = config.capital;
        let mut me = Self {
            pair: pair.to_string(),
            // Clone the whole config: the old field-by-field copy silently
            // dropped any key not listed (how max_positions went unread).
            config: config.clone(),
            state_dir: state_dir.to_string(),
            ema_fast: Ema::new(config.ema_fast),
            ema_slow: Ema::new(config.ema_slow),
            adx: Adx::new(14),
            choppiness: Choppiness::new(14),
            macd: Macd::default_12_26_9(),
            volume_sma: VolumeSma::new(20),
            rsi: Rsi::new(config.rsi_period),
            atr: Atr::new(14),
            position: None,
            pending_entry: None,
            pending_entry_cid: None,
            pending_entry_since_ms: 0,
            pending_entry_notional: 0.0,
            entry_seq: 0,
            pending_exits: std::collections::VecDeque::new(),
            exit_seq: 0,
            last_saved_position: parking_lot::Mutex::new(None),
            cancel_queue: Vec::new(),
            entry_attribution: None,
            pending_exit_qty: 0.0,
            position_initial_risk: 0.0,
            last_bar_ts: None,
            initial_capital: capital,
            realized_pnl: 0.0,
            last_price: 0.0,
            telegram,
            perp: None,
            entries_suppressed: false,
            force_close_pending: false,
            no_trade: TrendNoTradeCounters::default(),
            stop_exit_bar_ts: None,
            position_registry: None,
        };
        me.load_position();
        me
    }

    /// Attach a perp price source so open shorts are marked against the
    /// perpetual instead of the spot mid. Longs are unaffected.
    /// Share one position registry across every pair's trend instance so
    /// `config.max_positions` caps concurrent trend positions fleet-wide.
    pub fn with_position_registry(
        mut self,
        registry: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    ) -> Self {
        self.position_registry = Some(registry);
        self
    }

    /// Remember an exit booked at `px` so its fill can correct the P&L.
    /// Register a booked exit (see PendingExit) and return the client id its
    /// order must carry.
    fn arm_exit(&mut self, restore: TrendPosition, px: f64, qty: f64, booked_pnl: f64, row_id: Option<i64>) -> String {
        self.exit_seq += 1;
        let cid = format!("trend_{}_exit_{}", self.pair, self.exit_seq);
        self.pending_exits.push_back(PendingExit {
            cid: cid.clone(),
            close_side: close_side(restore.side),
            qty_total: qty,
            qty_open: qty,
            px,
            fee_rate: restore.fee_rate,
            booked_pnl,
            row_id,
            fill_value: 0.0,
            restore,
        });
        cid
    }

    /// An exit order left the book without (fully) filling — vetoed (e.g. under
    /// the $5 minimum), rejected as a naked sell, cancelled. The unfilled part
    /// was booked as sold: reverse that booking and give the quantity back to
    /// the position, so the coins are managed again instead of orphaned behind
    /// a phantom sale (audit D8).
    fn undo_dropped_exit(&mut self, client_order_id: &str) {
        let Some(i) = self.pending_exits.iter().position(|e| client_order_id.ends_with(&e.cid)) else { return };
        let pe = self.pending_exits.remove(i).expect("index from position()");
        let unfilled = pe.qty_open.max(0.0);
        if unfilled <= 1e-12 {
            return;
        }
        let share = unfilled / pe.qty_total.max(1e-12);
        let reversed = pe.booked_pnl * share;
        self.realized_pnl -= reversed;
        if let Some(row) = pe.row_id {
            if share >= 1.0 - 1e-9 {
                crate::strategy::trade_journal::delete_unified(row);
            } else {
                let avg_px = pe.fill_value / (pe.qty_total - unfilled).max(1e-12);
                crate::strategy::trade_journal::adjust_unified(row, -reversed, avg_px, 0.0);
            }
        }
        self.pending_exit_qty = (self.pending_exit_qty - unfilled).max(0.0);
        match self.position.as_mut() {
            Some(pos) => pos.remaining_qty += unfilled,
            None => {
                let mut pos = pe.restore.clone();
                pos.remaining_qty = unfilled;
                self.position = Some(pos);
            }
        }
        warn!("[{}] Exit order {} dropped unfilled — reversed ${:.2} booked P&L and restored {:.6} to the position",
            self.pair, pe.cid, reversed, unfilled);
        self.sync_position_slot();
        self.save_position();
    }

    /// True when `cid` (possibly owner-tagged) is one of this instance's exit orders.
    fn is_exit_cid(&self, cid: &str) -> bool {
        cid.contains(&format!("trend_{}_exit_", self.pair))
    }

    /// Fees booked with an exit: the entry-fee share plus the estimated exit fee.
    fn booked_fees(pos: &TrendPosition, px: f64, qty: f64) -> f64 {
        pos.entry_fee_per_unit * qty + pos.fee_rate * px * qty
    }

    /// Forget the outstanding entry (filled, cancelled or superseded).
    fn clear_pending_entry(&mut self) {
        self.pending_entry = None;
        self.pending_entry_cid = None;
        self.pending_entry_since_ms = 0;
        self.pending_entry_notional = 0.0;
    }

    /// True when `cid` (possibly owner-tagged, e.g. "owner:2#trend_XRP-USDT_entry_3")
    /// is one of this instance's entry orders.
    fn is_entry_cid(&self, cid: &str) -> bool {
        cid.contains(&format!("trend_{}_entry_", self.pair))
    }

    /// A pair holds a slot while it has a position or an entry order pending.
    fn holds_position_slot(&self) -> bool {
        self.position.is_some() || self.pending_entry.is_some()
    }

    fn sync_position_slot(&self) {
        if let Some(reg) = &self.position_registry {
            let mut set = reg.lock();
            if self.holds_position_slot() {
                set.insert(self.pair.clone());
            } else {
                set.remove(&self.pair);
            }
        }
    }

    /// True when other pairs already hold `max_positions` slots.
    fn position_slots_full(&self) -> bool {
        let max = self.config.max_positions;
        if max == 0 {
            return false;
        }
        match &self.position_registry {
            Some(reg) => {
                let set = reg.lock();
                set.iter().filter(|p| **p != self.pair).count() >= max
            }
            None => false,
        }
    }

    pub fn with_perp(mut self, perp: Arc<dyn PerpPriceSource>) -> Self {
        self.perp = Some(perp);
        self
    }

    fn build_close_context(
        &self,
        stop_loss: f64,
        take_profit: f64,
        r_multiple: Option<f64>,
        fees: Option<f64>,
    ) -> crate::strategy::trade_journal::TradeContext {
        let mut ctx = crate::strategy::trade_journal::TradeContext {
            sl_price: Some(stop_loss),
            tp_price: Some(take_profit),
            r_multiple,
            fees,
            // Trend P&L is already net of its real fees: no second deduction.
            pnl_is_net: true,
            ..Default::default()
        };
        if let Some(attribution) = &self.entry_attribution {
            ctx.context_json = crate::strategy::trade_journal::merge_regime_context_json(
                ctx.context_json.as_deref(),
                attribution,
            );
        }
        ctx
    }

    /// Log a close event to the journal (no-op if the journal is unavailable).
    #[allow(clippy::too_many_arguments)]
    fn log_close(
        &self,
        side: OrderSide,
        entry_price: f64,
        exit_price: f64,
        amount: f64,
        pnl: f64,
        stop_loss: f64,
        take_profit: f64,
        exit_reason: &str,
        now_ts: i64,
        entry_time: i64,
        fees: f64,
    ) -> Option<i64> {
        let duration = duration_minutes(now_ts, entry_time);
        let side_str = match side { OrderSide::Buy => "BUY", OrderSide::Sell => "SELL" };
        // Realized R against the ORIGINAL risk (entry → initial stop). After the
        // breakeven move the current stop equals the entry, so measuring from it
        // left r_multiple empty for exactly the winning trades (audit D11).
        let r_multiple = realized_r(pnl, amount, self.position_initial_risk, entry_price, stop_loss);
        let ctx = self.build_close_context(stop_loss, take_profit, r_multiple, Some(fees));
        crate::strategy::trade_journal::log_unified("trend", &self.pair, Some(side_str), Some(entry_price), Some(exit_price), Some(amount), pnl, Some(exit_reason), Some(duration), &ctx)
    }
    pub fn update_indicators(&mut self, bar: &Bar) {
        self.ema_fast.update(bar.close);
        self.ema_slow.update(bar.close);
        self.adx.update_bar(bar.open, bar.high, bar.low, bar.close);
        self.choppiness.update_bar(bar.open, bar.high, bar.low, bar.close, None);
        self.macd.update(bar.close);
        self.volume_sma.update(bar.volume);
        self.rsi.update(bar.close);
        self.atr.update_bar(bar.open, bar.high, bar.low, bar.close);
    }

    /// Global readiness gate — all indicators must be initialized.
    fn indicators_ready(&self) -> bool {
        self.ema_fast.is_initialized()
            && self.ema_slow.is_initialized()
            && self.adx.is_initialized()
            && self.choppiness.is_initialized()
            && self.macd.is_initialized()
            && self.rsi.is_initialized()
            && self.atr.is_initialized()
            && self.volume_sma.is_initialized()
    }

    /// Unified scoring — replaces binary gate + score with weighted 0–9 system.
    ///   ADX(0-3)  + CHOP(0-2) + VOL(0-2) + MACD(0-1) + RSI(0-1) = max 9
    fn compute_score(&self, dir: Direction, regime: Option<MarketRegime>, conf: f64) -> SignalScores {
        // ADX: trend strength (higher ADX = stronger trend)
        let adx_val = self.adx.adx();
        let adx = if adx_val > 50.0 { 3 }
                  else if adx_val > 30.0 { 2 }
                  else if adx_val > 20.0 { 1 }
                  else { 0 };

        // CHOP: trend quality (lower = cleaner trend, higher = choppy)
        let chop_val = self.choppiness.value();
        let chop = if chop_val < 30.0 { 2 }
                   else if chop_val < 50.0 { 1 }
                   else { 0 };

        // Volume: market participation
        let vol_ratio = self.volume_sma.volume_ratio();
        let volume = if vol_ratio > 1.5 { 2 }
                     else if vol_ratio > 0.9 { 1 }
                     else { 0 };

        // MACD: momentum alignment with direction
        let dir_sign = match dir {
            Direction::Up => 1.0,
            Direction::Down => -1.0,
            Direction::Flat => 0.0,
        };
        let macd = if dir != Direction::Flat
            && self.macd.histogram().signum() == dir_sign { 1 } else { 0 };

        // RSI: entry timing (not overbought for longs, not oversold for shorts)
        let rsi_val = self.rsi.value();
        let rsi_base = if self.config.rsi_long_max > 0.0 { self.config.rsi_long_max } else { 65.0 };
        let rsi_long_max = effective_rsi_long_max(rsi_base, strong_confirmed_trend(regime, conf, adx_val));
        let rsi = match dir {
            Direction::Up if rsi_val < rsi_long_max => 1,
            Direction::Down if rsi_val > 35.0 => 1,
            _ => 0,
        };

        let total = adx + chop + volume + macd + rsi;
        SignalScores { adx, chop, volume, macd, rsi, total }
    }

    /// Layer 2: DIRECTION — +1 / -1 / 0
    fn direction(&self, price: f64) -> Direction {
        let ema_fast_val = self.ema_fast.value();
        let ema_slow_val = self.ema_slow.value();
        if ema_fast_val > ema_slow_val && price > ema_slow_val {
            Direction::Up
        } else if ema_fast_val < ema_slow_val && price < ema_slow_val {
            Direction::Down
        } else {
            Direction::Flat
        }
    }

    fn activation_block_reason(&self, price: f64, regime: Option<MarketRegime>, conf: f64) -> Option<String> {
        let dir = self.direction(price);
        if self.config.trade_shorts {
            if dir == Direction::Flat {
                return Some("direction gate (flat)".to_string());
            }
        } else if dir != Direction::Up {
            return Some(match dir {
                Direction::Down => "direction gate (shorts disabled)".to_string(),
                Direction::Flat => "direction gate (flat)".to_string(),
                Direction::Up => unreachable!(),
            });
        }

        // Trend-strength gate: never enter a pair with no real trend, even if
        // the weighted score clears the threshold on volume/RSI alone. Without
        // this a ranging pair (ADX≈0) enters then immediately trips the
        // "ADX dying" exit → an entry/exit churn loop (XRP logged 1,807 such
        // trades in one day on a no-trend pair).
        let adx_gate = if self.config.adx_gate_threshold > 0.0 { self.config.adx_gate_threshold } else { 20.0 };
        if self.adx.adx() < adx_gate {
            return Some(format!("ADX gate ({:.1} < {:.1})", self.adx.adx(), adx_gate));
        }

        let threshold = if self.config.entry_score_threshold > 0 { self.config.entry_score_threshold } else { 5 };
        let scores = self.compute_score(dir, regime, conf);
        if scores.total < threshold {
            return Some(format!("score gate (need {} more)", threshold - scores.total));
        }
        None
    }

    /// Activate — enter when score meets threshold AND direction is clear.
    /// True while no bar has closed since the last stop-out (see stop_exit_bar_ts).
    fn in_stop_cooldown(&self) -> bool {
        match self.stop_exit_bar_ts {
            Some(at) => self.last_bar_ts.unwrap_or(i64::MIN) <= at,
            None => false,
        }
    }

    fn should_activate(&self, price: f64, regime: Option<MarketRegime>, conf: f64) -> bool {
        self.activation_block_reason(price, regime, conf).is_none()
    }

    /// Layer 5: EXIT — ADX dying OR direction flipped.
    fn should_exit_signal(&self, price: f64, entry_dir: Direction) -> (bool, String) {
        let adx_exit = if self.config.adx_exit_threshold > 0.0 { self.config.adx_exit_threshold } else { 20.0 };
        if self.adx.adx() < adx_exit {
            return (true, format!("ADX dying ({:.1}<{:.0})", self.adx.adx(), adx_exit));
        }
        let current_dir = self.direction(price);
        if current_dir != entry_dir && current_dir != Direction::Flat {
            return (true, "Direction flipped".to_string());
        }
        (false, String::new())
    }

    pub fn calculate_stop_loss(&self, entry_price: f64, side: OrderSide) -> f64 {
        // Stop sits on the losing side of entry: below for longs, above for shorts.
        let dist = 2.0 * self.atr.value();
        match side {
            OrderSide::Buy => entry_price - dist,
            OrderSide::Sell => entry_price + dist,
        }
    }

    fn calculate_quantity(&self, entry_price: f64, stop_loss: f64, side: OrderSide) -> f64 {
        // Stop distance is always positive regardless of side (stop is on the
        // losing side; for shorts that's above entry, so stop−entry not entry−stop).
        let sl_distance = match side {
            OrderSide::Buy => entry_price - stop_loss,
            OrderSide::Sell => stop_loss - entry_price,
        };
        if sl_distance <= 0.0 { return 0.0; }
        let current_capital = self.config.capital + self.realized_pnl;
        let risk_amount = current_capital * (self.config.risk_per_trade_pct / 100.0);
        let max_position_value = current_capital * (self.config.max_position_pct / 100.0);
        let qty_by_risk = risk_amount / sl_distance;
        let max_qty = max_position_value / entry_price;
        qty_by_risk.min(max_qty)
    }

    pub fn position(&self) -> Option<&TrendPosition> { self.position.as_ref() }

    fn position_file_path(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.state_dir).join(format!("{}_trend_position.json", self.pair.replace("-", "_")))
    }

    fn save_position(&self) {
        let path = self.position_file_path();
        if let Some(pos) = &self.position {
            let state = TrendPositionState {
                position: pos.clone(),
                realized_pnl: self.realized_pnl,
                pending_exit_qty: self.pending_exit_qty,
                initial_risk: self.position_initial_risk,
                regime_attribution: self.entry_attribution.clone(),
            };
            match serde_json::to_string_pretty(&state) {
                Ok(json) => {
                    let mut last = self.last_saved_position.lock();
                    if last.as_deref() == Some(json.as_str()) {
                        return; // unchanged since the last write
                    }
                    // Atomic replace: a crash mid-write must not leave a torn
                    // file that the next boot cannot parse (losing the position).
                    let tmp = path.with_extension("json.tmp");
                    match fs::write(&tmp, &json).and_then(|_| fs::rename(&tmp, &path)) {
                        Ok(()) => *last = Some(json),
                        Err(e) => warn!("Failed to save trend position for {}: {}", self.pair, e),
                    }
                }
                Err(e) => warn!("Failed to serialize trend position for {}: {}", self.pair, e),
            }
        } else {
            let mut last = self.last_saved_position.lock();
            if last.as_deref() == Some("") {
                return;
            }
            let _ = fs::remove_file(&path);
            *last = Some(String::new());
        }
    }

    fn load_position(&mut self) {
        let path = self.position_file_path();
        if !path.exists() { return; }
        match fs::read_to_string(&path) {
            Ok(content) => {
                match serde_json::from_str::<TrendPositionState>(&content) {
                    Ok(state) => {
                        let mut pos = state.position;
                        let legacy_filled = [
                            pos.tp_levels.get(0).map_or(false, |tp| tp.filled),
                            pos.tp_levels.get(1).map_or(false, |tp| tp.filled),
                        ];
                        let stop_risk = match pos.side {
                            OrderSide::Buy => pos.entry_price - pos.stop_loss,
                            OrderSide::Sell => pos.stop_loss - pos.entry_price,
                        }.max(0.0);
                        let legacy_target_risk = pos.tp_levels.first()
                            .map(|tp| (tp.price - pos.entry_price).abs())
                            .filter(|risk| *risk > 0.0)
                            .unwrap_or(0.0);
                        let stored_risk = if state.initial_risk > 0.0 {
                            state.initial_risk
                        } else if stop_risk > 0.0 {
                            stop_risk
                        } else {
                            legacy_target_risk
                        };
                        // New state files retain the original stop distance,
                        // which survives breakeven promotion. Very old files
                        // may have lost it; use the legacy TP1 distance first,
                        // then the trail excursion, otherwise a small non-zero
                        // fallback so a migrated ladder never collapses onto
                        // entry.
                        let migration_risk = if stored_risk > 0.0 {
                            stored_risk
                        } else {
                            pos.trailing_stop
                                .map(|trail| (trail - pos.entry_price).abs())
                                .filter(|risk| *risk > 0.0)
                                .unwrap_or(pos.entry_price.abs() * 0.01)
                        };
                        self.position_initial_risk = migration_risk;
                        self.pending_exit_qty = state.pending_exit_qty;
                        // Normalize every restored ladder to the fixed hybrid
                        // targets. Preserve only TP1/TP2 filled flags; legacy
                        // TP3 is intentionally discarded.
                        let migration_stop = match pos.side {
                            OrderSide::Buy => pos.entry_price - migration_risk,
                            OrderSide::Sell => pos.entry_price + migration_risk,
                        };
                        let mut hybrid_levels = TrendPosition::calculate_tp_levels(
                            pos.entry_price,
                            migration_stop,
                            self.config.risk_reward_ratio,
                            0.0,
                            pos.side,
                        );
                        hybrid_levels[0].filled = legacy_filled[0];
                        hybrid_levels[1].filled = legacy_filled[1];
                        pos.tp_levels = hybrid_levels;
                        pos.restored = true; // reconcile on the first on_tick after load
                        // Back-fill the funding clock for old state files written
                        // before last_funding_time existed (serde default 0). A
                        // literal 0 would make the first post-restart tick pass
                        // the 8h gate immediately and charge a full interval on
                        // a position held only minutes. Measure from entry instead.
                        if pos.last_funding_time == 0 && pos.entry_time > 0 {
                            pos.last_funding_time = pos.entry_time;
                        }
                        self.position = Some(pos);
                        self.entry_attribution = state.regime_attribution;
                        self.realized_pnl = state.realized_pnl;
                    }
                    Err(e) => warn!("Failed to parse trend position for {}: {}", self.pair, e),
                }
            }
            Err(e) => warn!("Failed to read trend position for {}: {}", self.pair, e),
        }
    }

    fn notify_exit(&self, exit_price: f64, pnl: f64, reason: &str) {
        let msg = trend_exit_message(&self.pair, reason, exit_price, pnl, self.realized_pnl);
        // Fire-and-forget: never block the tick loop on Telegram latency.
        let tg = self.telegram.clone_for_signal();
        tokio::spawn(async move { let _ = tg.send(&msg).await; });
    }

    /// Ping on position open so a new trade is visible immediately (trend
    /// previously only notified on exit). Mirrors notify_exit's fire-and-forget.
    fn notify_entry(&self, entry_price: f64, qty: f64, stop_loss: f64, side: OrderSide) {
        let msg = trend_entry_message(&self.pair, side, entry_price, qty, stop_loss);
        let tg = self.telegram.clone_for_signal();
        tokio::spawn(async move { let _ = tg.send(&msg).await; });
    }
}

#[async_trait]
impl Strategy for TrendStrategy {
    fn name(&self) -> &str { "trend" }
    fn trading_pair(&self) -> &str { &self.pair }

    fn realized_pnl(&self) -> f64 { self.realized_pnl }
    fn deployed_capital(&self) -> f64 {
        self.position.as_ref().map_or(0.0, |p| p.remaining_qty * p.entry_price) + self.pending_entry_notional
    }

    fn pending_cancels(&mut self) -> Vec<String> {
        std::mem::take(&mut self.cancel_queue)
    }

    fn on_order_dropped(&mut self, client_order_id: &str) {
        if self.pending_entry.is_some() && self.is_entry_cid(client_order_id) {
            info!("[{}] Entry order {} dropped without a fill — clearing it", self.pair, client_order_id);
            self.clear_pending_entry();
            return;
        }
        if self.is_exit_cid(client_order_id) {
            self.undo_dropped_exit(client_order_id);
        }
    }

    fn persisted_long(&self) -> Option<(f64, f64)> {
        self.position.as_ref()
            .filter(|p| p.side == OrderSide::Buy && p.remaining_qty > 1e-12)
            .map(|p| (p.remaining_qty, p.entry_price))
    }

    fn tracked_base_qty(&self) -> f64 {
        // Spot longs only; a paper spot short holds no coins.
        self.position.as_ref()
            .filter(|p| p.side == OrderSide::Buy)
            .map_or(0.0, |p| p.remaining_qty)
    }

    /// C1: suppress NEW entries while open-position management (trailing,
    /// breakeven, TP ladder, funding) keeps running. Sets `entries_suppressed`
    /// ONLY — does NOT set `force_close_pending`, so an open position is NOT
    /// closed by a routing-layer pause. Resume (`set_paused(false)`) clears
    /// both flags so a stale `force_close_pending` from a prior `force_flat`
    /// doesn't linger into the next active window.
    fn set_paused(&mut self, paused: bool) {
        self.entries_suppressed = paused;
        if !paused {
            self.force_close_pending = false;
        }
    }

    /// C2: close any open position at the current mid (Market, reduce-only),
    /// cancel nothing (trend places no resting orders — exits are reactive),
    /// and suppress new entries until the next non-flat routing decision. Sets
    /// BOTH `entries_suppressed` (block new entries) AND `force_close_pending`
    /// (close the open position on the next on_tick).
    /// Mirrors the in-tick exit path: optimistic state clear + journal + notify.
    fn force_flat(&mut self) {
        self.entries_suppressed = true;
        self.force_close_pending = true;
        // No reactive cancel: trend emits Market exits in-tick with no cid the
        // engine tracks; there is no resting order book to cancel here.
    }

    async fn on_tick(&mut self, ctx: &TickContext) -> Result<Vec<OrderRequest>> {
        let mut orders = Vec::new();

        // Only process NEW bars since last tick (same pattern as GridStrategy)
        let bars_to_process: &[Bar] = match self.last_bar_ts {
            None => &ctx.recent_bars[..],
            Some(last) => {
                let start = ctx.recent_bars.partition_point(|b| b.timestamp <= last);
                &ctx.recent_bars[start..]
            }
        };

        for bar in bars_to_process {
            self.update_indicators(bar);
        }
        if let Some(b) = ctx.recent_bars.last() {
            self.last_bar_ts = Some(self.last_bar_ts.map_or(b.timestamp, |t| t.max(b.timestamp)));
        }
        self.sync_position_slot();

        if !self.indicators_ready() {
            self.no_trade.warmup += 1;
            return Ok(orders);
        }

        // Require a live order-book quote. The previous fallback to
        // recent_bars.last().close let the strategy trade at a stale bar close
        // when the order book was empty — most importantly during bar-replay
        // warmup on restart, where the replay ctx has an empty order book, so
        // every historical bar's close became "current_price" and fired phantom
        // TP exits at prices the live market never reached (ETH "exits" at
        // $1832.52 while real ETH was ~$1.6k). No live quote => hold.
        let mut current_price = ctx.order_book.mid_price().unwrap_or(0.0);
        if current_price <= 0.0 {
            self.no_trade.no_quote += 1;
            return Ok(orders);
        }
        // Open SHORT positions are marked against the perp feed (configurable),
        // so short MTM/triggers/exits reflect the perpetual, not spot. Longs and
        // no-position ticks keep the spot mid. On perp fetch failure, fall back
        // to spot and warn. The perp override is intentionally short-only: a
        // paper spot short is a naked-balance fiction whose only honest signal
        // is the perp mark; longs already trade real spot.
        if let Some(p) = &self.perp {
            let is_short = self.position.as_ref().map_or(false, |pos| pos.side == OrderSide::Sell);
            if is_short {
                match p.mark(&self.pair).await {
                    Some(mark) if mark > 0.0 => { current_price = mark; }
                    _ => warn!("perp mark unavailable for {}; using spot mid", self.pair),
                }
            }
        }
        self.last_price = current_price;
        // A perp source is attached AND this is (or becomes) a SHORT position →
        // exits must be Market, not Limit-at-perp (see exit_order_req).
        let perp_attached = self.perp.is_some();

        // C2: routing layer forced flat — close any open position at market
        // immediately and return. Entries are also suppressed (force_flat set
        // the flag), so we won't reopen on this or subsequent ticks until the
        // engine clears entries_suppressed via set_paused(false). Mirrors the
        // in-tick exit path: optimistic state clear + journal + notify + Market.
        // NOTE: gated on `force_close_pending`, NOT `entries_suppressed` — a
        // plain `set_paused(true)` suppresses new entries but lets the full
        // management path (funding, breakeven, trailing, TP ladder) run below.
        if self.force_close_pending {
            if let Some(cid) = self.pending_entry_cid.clone() {
                self.cancel_queue.push(cid);
                self.clear_pending_entry();
            }
            if let Some(pos) = self.position.take() {
                let side = pos.side;
                let entry = pos.entry_price;
                let qty = pos.remaining_qty;
                let sl = pos.stop_loss;
                let tp_target = pos.tp_levels.last().map(|t| t.price).unwrap_or(entry);
                let et = pos.entry_time;
                let pnl = net_trade_pnl(side, entry, current_price, qty, pos.entry_fee_per_unit, pos.fee_rate);
                self.realized_pnl += pnl;
                self.pending_entry = None;
                self.pending_exit_qty = 0.0;
                let fees = Self::booked_fees(&pos, current_price, qty);
                let row = self.log_close(side, entry, current_price, qty, pnl, sl, tp_target, "force_flat", ctx.timestamp, et, fees);
                let cid = self.arm_exit(pos.clone(), current_price, qty, pnl, row);
                self.notify_exit(current_price, pnl, "force_flat");
                let (_ot, price_opt) = exit_order_req(perp_attached, side, current_price);
                orders.push(OrderRequest {
                    symbol: self.pair.clone(), side: close_side(side), reduce_only: true,
                    order_type: OrderTypeReq::Market, price: price_opt,
                    quantity: qty, time_in_force: Some(TimeInForceReq::Gtc), client_order_id: Some(cid),
                });
                self.save_position();
            }
            return Ok(orders);
        }

        // Funding accrual on open shorts, once per 8h (28_800_000 ms — ctx.timestamp
        // and entry_time are both milliseconds), using the perp funding rate.
        // Positive rate → short PAYS (negative pnl); negative rate → short RECEIVES.
        // Two-phase borrow: read side+last_funding_time via as_ref, await the rate
        // (no borrow held across .await), then as_mut to mutate + journal.
        if self.config.funding_accrual {
            if let Some(p) = &self.perp {
                // Three states: gate closed (None, false), gate open + rate fetched
                // (Some(rate), _), gate open + rate unavailable (None, true → warn).
                let mut accrue: Option<f64> = None;
                let mut gate_open_but_unavailable = false;
                if let Some(pos) = self.position.as_ref() {
                    if pos.side == OrderSide::Sell && ctx.timestamp - pos.last_funding_time >= 28_800_000 {
                        match p.funding_rate(&self.pair).await {
                            Some(rate) => accrue = Some(rate),
                            None => gate_open_but_unavailable = true,
                        }
                    }
                }
                if gate_open_but_unavailable {
                    // Persistent perp-feed outage would otherwise accrue zero
                    // funding with zero log signal. Surface it so operators can
                    // see the feed is down (deployment note tells them to watch).
                    // Do NOT advance last_funding_time — retry next tick.
                    warn!("funding rate unavailable for {}; will retry next tick", self.pair);
                }
                if let Some(rate) = accrue {
                    if let Some(pos) = self.position.as_mut() {
                        let notional = pos.entry_price * pos.remaining_qty;
                        let funding_pnl = -rate * notional; // positive rate -> short pays
                        self.realized_pnl += funding_pnl;
                        pos.last_funding_time = ctx.timestamp;
                        crate::strategy::trade_journal::log_unified(
                            "trend", &self.pair, Some("SELL"),
                            None, None, Some(0.0), funding_pnl, Some("funding"), None,
                            &crate::strategy::trade_journal::TradeContext::default(),
                        );
                        debug!("funding accrued on {}: rate={} pnl={}", self.pair, rate, funding_pnl);
                    }
                }
            }
        }

        // ── If in position: check exits ──
        // Snapshot entry metadata for journaling (all fields Copy; fixed at entry,
        // so valid for the whole tick). Captured before the mutable borrow below.
        let snap = self.position.as_ref().map(|p| {
            let risk = (p.entry_price - p.stop_loss).abs();
            let sign = if p.side == OrderSide::Buy { 1.0 } else { -1.0 };
            // TP1 (nearest target) for the audit log. If tp_levels is empty
            // (e.g. restored from disk), compute it from entry + 1× risk so
            // we never log TP = entry (which looked nonsensical on the DOGE trade).
            let tp_target = p.tp_levels.first().map(|t| t.price)
                .unwrap_or_else(|| p.entry_price + sign * risk * 1.0);
            (p.side, p.entry_price, p.stop_loss, tp_target, p.entry_time)
        });
        // Restore reconciliation: a position just loaded from disk may have TP
        // levels already below the current price (they "happened" while we were
        // down). Mark those TPs filled WITHOUT re-firing notifications/orders,
        // and skip exit evaluation for this one tick — a restart must not
        // liquidate the position with a catch-up burst.
        let mut skip_exits_for_restore = false;
        if let Some(pos) = &mut self.position {
            if pos.restored {
                for tp in pos.tp_levels.iter_mut() {
                    if !tp.filled && tp_hit(pos.side, current_price, tp.price) {
                        tp.filled = true;
                    }
                }
                pos.restored = false;
                skip_exits_for_restore = true;
            }
        }
        if skip_exits_for_restore {
            self.save_position();
            return Ok(orders);
        }

        if let Some(pos) = &mut self.position {
            if current_price > pos.highest_since_entry { pos.highest_since_entry = current_price; }
            if current_price < pos.lowest_since_entry { pos.lowest_since_entry = current_price; }

            // ── Breakeven + trailing stop (merged: let winners run) ──────────
            // Replaces the old separate hard-stop + trailing-stop checks.
            // Flow: initial stop (-2·ATR) → promote to breakeven (entry) at +1R
            // → trail ratchets tighter as the trend extends. The effective stop
            // is the TIGHTER of {stop_loss, trailing_stop}. One check, one exit.
            //
            // 1. Breakeven promotion: once price reaches +1R, move stop_loss to
            //    entry. This eliminates downside risk after the trade proves
            //    itself (+1R = entry+risk). Fires at most once — after stop_loss
            //    == entry, `not_yet_promoted` is false and it never re-fires.
            let risk = match pos.side {
                OrderSide::Buy => (pos.entry_price - pos.stop_loss).max(0.0),
                OrderSide::Sell => (pos.stop_loss - pos.entry_price).max(0.0),
            };
            if risk > 0.0 {
                let reached_1r = match pos.side {
                    OrderSide::Buy => current_price >= pos.entry_price + risk,
                    OrderSide::Sell => current_price <= pos.entry_price - risk,
                };
                if reached_1r {
                    let not_yet_promoted = match pos.side {
                        OrderSide::Buy => pos.stop_loss < pos.entry_price,
                        OrderSide::Sell => pos.stop_loss > pos.entry_price,
                    };
                    if not_yet_promoted {
                        pos.stop_loss = pos.entry_price;
                    }
                }
            }

            // 2. Update trailing stop (Chandelier Exit from highest/lowest).
            // Chandelier multiplier: the one knob the operator edits in the yaml.
            // Fallback 2.0 only binds if the field is missing/zero; Task 4 makes
            // AppConfig::load reject <= 0 so this never silently falls back in prod.
            let base_mult = if self.config.trailing_stop_atr_mult > 0.0 {
                self.config.trailing_stop_atr_mult
            } else {
                2.0
            };
            let atr_mult = effective_trailing_mult(
                base_mult,
                strong_confirmed_trend(ctx.regime, ctx.regime_confidence, self.adx.adx()),
            );
            let atr_val = self.atr.value();
            let new_trail = match pos.side {
                OrderSide::Buy => pos.highest_since_entry - atr_mult * atr_val,
                OrderSide::Sell => pos.lowest_since_entry + atr_mult * atr_val,
            };
            pos.trailing_stop = Some(match pos.trailing_stop {
                Some(prev) => match pos.side {
                    OrderSide::Buy => new_trail.max(prev),    // ratchet up for longs
                    OrderSide::Sell => new_trail.min(prev),   // ratchet down for shorts
                },
                None => new_trail,
            });

            // 3. Effective stop = the TIGHTER of stop_loss and trailing_stop.
            //    Before +1R: stop_loss (initial -2·ATR) is tighter than the trail
            //    (which starts wider). After +1R: stop_loss = entry (breakeven);
            //    trail ratchets above entry as the trend extends → trail becomes
            //    tighter. One exit point.
            let effective_stop = match pos.trailing_stop {
                Some(ts) => match pos.side {
                    OrderSide::Buy => pos.stop_loss.max(ts),   // higher = tighter for longs
                    OrderSide::Sell => pos.stop_loss.min(ts),   // lower = tighter for shorts
                },
                None => pos.stop_loss,
            };

            // 4. Check the effective stop — full remaining qty, Market (gap-safe).
            let hit = match pos.side {
                OrderSide::Buy => current_price <= effective_stop,
                OrderSide::Sell => current_price >= effective_stop,
            };
            if hit {
                let side = pos.side;
                let entry = pos.entry_price;
                let qty = pos.remaining_qty;
                let pnl = net_trade_pnl(side, entry, current_price, qty, pos.entry_fee_per_unit, pos.fee_rate);
                let is_breakeven = (effective_stop - pos.entry_price).abs() < 1e-9;
                let reason = if is_breakeven { "breakeven_stop" } else { "trailing_stop" };
                let before = pos.clone();
                let fees = Self::booked_fees(&before, current_price, qty);
                self.stop_exit_bar_ts = Some(self.last_bar_ts.unwrap_or(i64::MIN));
                self.realized_pnl += pnl;
                self.position = None;
                self.pending_entry = None;
                self.pending_exit_qty = 0.0;
                let row = match snap {
                    Some((s, ep, sl, tp_target, et)) =>
                        self.log_close(s, ep, current_price, qty, pnl, sl, tp_target, reason, ctx.timestamp, et, fees),
                    None => None,
                };
                let cid = self.arm_exit(before, current_price, qty, pnl, row);
                self.notify_exit(current_price, pnl, reason);
                orders.push(OrderRequest {
                    symbol: self.pair.clone(), side: close_side(side), reduce_only: true,
                    order_type: OrderTypeReq::Market, price: None,
                    quantity: qty, time_in_force: Some(TimeInForceReq::Gtc), client_order_id: Some(cid),
                });
                self.save_position();
                return Ok(orders);
            }

            // TP partial exits — collect events to journal after the mutable borrow ends.
            let tp_side = pos.side;
            let tp_entry = pos.entry_price;
            let tp_fee_pu = pos.entry_fee_per_unit;
            let tp_fee_rate = pos.fee_rate;
            // (qty, pnl, reason, position before the slice, order index)
            let mut tp_exits: Vec<(f64, f64, &'static str, TrendPosition, usize)> = Vec::new();
            for idx in 0..pos.tp_levels.len() {
                if pos.tp_levels[idx].filled { continue; }
                if tp_hit(tp_side, current_price, pos.tp_levels[idx].price) {
                    let sell_qty = pos.remaining_qty * pos.tp_levels[idx].close_pct;
                    if sell_qty > 0.0 {
                        let before = pos.clone();
                        pos.tp_levels[idx].filled = true;
                        pos.remaining_qty -= sell_qty;
                        let pnl = net_trade_pnl(tp_side, tp_entry, current_price, sell_qty, tp_fee_pu, tp_fee_rate);
                        self.realized_pnl += pnl;
                        self.pending_exit_qty += sell_qty;
                        let reason = if idx == 0 { "tp1" } else { "tp2" };
                        tp_exits.push((sell_qty, pnl, reason, before, orders.len()));
                        let (ot, price_opt) = exit_order_req(perp_attached, tp_side, current_price);
                        orders.push(OrderRequest {
                            symbol: self.pair.clone(), side: close_side(tp_side), reduce_only: true,
                            order_type: ot, price: price_opt,
                            quantity: sell_qty, time_in_force: Some(TimeInForceReq::Gtc), client_order_id: None,
                        });
                        if pos.remaining_qty <= 0.0001 { self.position = None; self.pending_entry = None; self.save_position(); break; }
                    }
                }
            }
            // Journal TP fills now that `pos` is no longer borrowed, and tag each
            // TP order with its exit id.
            for (qty, pnl, reason, before, order_idx) in tp_exits {
                let fees = Self::booked_fees(&before, current_price, qty);
                let row = match snap {
                    Some((s, ep, sl, tp_target, et)) =>
                        self.log_close(s, ep, current_price, qty, pnl, sl, tp_target, reason, ctx.timestamp, et, fees),
                    None => None,
                };
                let cid = self.arm_exit(before, current_price, qty, pnl, row);
                orders[order_idx].client_order_id = Some(cid);
                self.notify_exit(current_price, pnl, reason);
            }
            if self.position.is_none() { return Ok(orders); }

            // Direction flip / ADX exit
            if let Some(pos) = &self.position {
                let entry_dir = match pos.side { OrderSide::Buy => Direction::Up, OrderSide::Sell => Direction::Down };
                let (exit, _reason) = self.should_exit_signal(current_price, entry_dir);
                if exit {
                    let side = pos.side;
                    let entry = pos.entry_price;
                    let qty = pos.remaining_qty;
                    let pnl = net_trade_pnl(side, entry, current_price, qty, pos.entry_fee_per_unit, pos.fee_rate);
                    let before = pos.clone();
                    let fees = Self::booked_fees(&before, current_price, qty);
                    self.realized_pnl += pnl;
                    self.position = None;
                    self.pending_entry = None;
                    self.pending_exit_qty = 0.0;
                    let row = match snap {
                        Some((s, ep, sl, tp_target, et)) =>
                            self.log_close(s, ep, current_price, qty, pnl, sl, tp_target, "signal_exit", ctx.timestamp, et, fees),
                        None => None,
                    };
                    let cid = self.arm_exit(before, current_price, qty, pnl, row);
                    self.notify_exit(current_price, pnl, "signal_exit");
                    let (ot, price_opt) = exit_order_req(perp_attached, side, current_price);
                    orders.push(OrderRequest {
                        symbol: self.pair.clone(), side: close_side(side), reduce_only: true,
                        order_type: ot, price: price_opt,
                        quantity: qty, time_in_force: Some(TimeInForceReq::Gtc), client_order_id: Some(cid),
                    });
                    self.save_position();
                    return Ok(orders);
                }
                }
            }

        // Persist any trailing stop / TP updates from this tick
        self.save_position();

        // ── No position: check for entry ──
        // Skip during warmup replay (ctx.replay) so restarts don't regenerate
        // ghost positions/trades from historical bars — indicators still warm.
        // Skip when entries are suppressed (paused / force_flat) — the engine's
        // routing layer set this; exits above still ran, so open positions unwind.
        // ML regime gate: skip NEW entries in Ranging/Danger at sufficient
        // confidence. Entries only — the position-management path below this
        // block continues to run (exits, trailing, TP ladder). regime=None
        // (replay without --regime-file, or pre-ML) → TA decides, back-compat.
        let entry_blocked_by_regime = self.config.regime_gate
            && matches!(
                ctx.regime,
                Some(MarketRegime::Ranging) | Some(MarketRegime::Danger)
            )
            && ctx.regime_confidence >= self.config.min_regime_confidence;

        // An entry order is already waiting for its fill. Paper mode holds fills
        // for PAPER_FILL_COOLDOWN_MS (5 s) after any fill on the symbol, so right
        // after an exit the entry rests for several ticks. Without this gate every
        // tick placed another entry — 2026-11-27: 144 XRP buys in 5 s, 27 filled,
        // the whole paper book ended up in XRP. Stale entries are cancelled.
        if self.position.is_none() && self.pending_entry.is_some() {
            if ctx.timestamp - self.pending_entry_since_ms > PENDING_ENTRY_TIMEOUT_MS {
                if let Some(cid) = self.pending_entry_cid.clone() {
                    warn!("[{}] Entry order {} unfilled after {}s — cancelling", self.pair, cid,
                        PENDING_ENTRY_TIMEOUT_MS / 1000);
                    self.cancel_queue.push(cid);
                }
                self.clear_pending_entry();
            }
            self.sync_position_slot();
            return Ok(orders);
        }

        if self.position.is_none() {
            if ctx.replay {
                self.no_trade.replay += 1;
            } else if self.entries_suppressed {
                self.no_trade.suppressed += 1;
            } else if entry_blocked_by_regime {
                self.no_trade.regime += 1;
            } else if self.in_stop_cooldown() {
                self.no_trade.cooldown += 1;
            } else if let Some(reason) = self.activation_block_reason(current_price, ctx.regime, ctx.regime_confidence) {
                if reason.starts_with("direction") {
                    self.no_trade.direction += 1;
                } else if reason.starts_with("ADX") {
                    self.no_trade.adx += 1;
                } else if reason.starts_with("score") {
                    self.no_trade.score += 1;
                }
                // Log WHY entry was skipped — score breakdown, direction, threshold
                let dir = self.direction(current_price);
                let scores = self.compute_score(dir, ctx.regime, ctx.regime_confidence);
                let threshold = if self.config.entry_score_threshold > 0 { self.config.entry_score_threshold } else { 5 };
                debug!(
                    "[{}] Entry skipped: {} | dir={:?} score={}/{} need≥={} | ADX={:.1} CHOP={:.0} VOL={:.2} MACD={} RSI={:.1}",
                    self.pair, reason, dir, scores.total, 9, threshold,
                    self.adx.adx(), self.choppiness.value(),
                    self.volume_sma.volume_ratio(),
                    scores.macd, self.rsi.value()
                );
            } else if self.position_slots_full() {
                self.no_trade.positions += 1;
                debug!(
                    "[{}] Entry skipped: max_positions={} reached across pairs",
                    self.pair, self.config.max_positions
                );
            } else {
                let side = entry_side_for(self.direction(current_price));
                let stop_loss = self.calculate_stop_loss(current_price, side);
                let quantity = self.calculate_quantity(current_price, stop_loss, side);
                // Phase B2: cap to available free capital (compute-then-cap).
                let quantity = match &ctx.capital {
                    Some(cm) => {
                        let notional = quantity * current_price;
                        let granted = cm.request_capital("trend", notional);
                        if notional > 0.0 { quantity * granted / notional } else { 0.0 }
                    }
                    None => quantity,
                };
                if quantity > 0.0 {
                    let regime_at_entry = ctx.regime.map(|regime| match regime {
                        MarketRegime::Ranging => "ranging",
                        MarketRegime::Trending => "trending",
                        MarketRegime::Danger => "danger",
                    }.to_string());
                    let gate_decision = if ctx.regime.is_some() {
                        "allowed"
                    } else if self.config.regime_gate {
                        "ml_unavailable"
                    } else {
                        "ta_fallback"
                    };
                    self.entry_attribution = Some(crate::strategy::trade_journal::RegimeAttribution {
                        regime_at_entry,
                        regime_confidence: ctx.regime.map(|_| ctx.regime_confidence),
                        regime_model_version: ctx.regime_model_version.clone(),
                        regime_artifact_sha256: ctx.regime_artifact_sha256.clone(),
                        regime_feature_contract_hash: ctx.regime_feature_contract_hash.clone(),
                        ml_gate_decision: Some(gate_decision.to_string()),
                        router_mode: ctx.router_mode.clone(),
                        router_action: ctx.router_action.clone(),
                        router_engine: ctx.router_engine.clone(),
                        router_size_mult: ctx.router_size_mult,
                        decision_timestamp: Some(ctx.timestamp),
                        ml_age_ms: ctx.regime_age_ms,
                    });
                    // Record entry intent: the Fill struct carries no reduce_only,
                    // so on_fill can't otherwise tell this opening fill from a
                    // closing one. Consumed by on_fill when the entry fills.
                    self.entry_seq += 1;
                    let cid = format!("trend_{}_entry_{}", self.pair, self.entry_seq);
                    self.pending_entry = Some(side);
                    self.pending_entry_cid = Some(cid.clone());
                    self.pending_entry_since_ms = ctx.timestamp;
                    self.pending_entry_notional = quantity * current_price;
                    orders.push(OrderRequest {
                        symbol: self.pair.clone(), side, reduce_only: false,
                        order_type: OrderTypeReq::Limit, price: Some(current_price),
                        quantity, time_in_force: Some(TimeInForceReq::Gtc), client_order_id: Some(cid),
                    });
                } else {
                    self.no_trade.capital += 1;
                }
            }
        }
        self.sync_position_slot();
        Ok(orders)
    }

    async fn on_fill(&mut self, fill: &Fill) -> Result<Vec<OrderRequest>> {
        // An entry fill opens a position in the side recorded at order time. The
        // Fill struct carries no reduce_only, so `pending_entry` (set when the
        // entry order was placed) is the only way to tell an opening fill from a
        // closing one when the position is already flat. Reactive exit paths
        // book PnL and remaining quantity at detection time; pending_exit_qty
        // prevents their matching fills from deducting the same quantity again.
        // Classify the fill. Tagged entry orders are recognised by client id;
        // untagged fills (legacy / direct test calls with no client id) fall back
        // to the pending_entry intent. Exit orders carry an owner tag but no
        // entry id, so they can never open a position.
        let tagged_entry = fill.client_order_id.as_deref().map_or(false, |c| self.is_entry_cid(c));
        let legacy_entry = fill.client_order_id.is_none() && self.pending_entry.is_some();
        if tagged_entry && self.position.is_some() {
            // A second fill for an entry (late fill after a cancel race, or a
            // partial fill). Merge it into the position rather than letting it
            // reduce the position and orphan the inventory.
            if let Some(pos) = self.position.as_mut() {
                let total = pos.remaining_qty + fill.quantity;
                if total > 0.0 {
                    pos.entry_price = (pos.entry_price * pos.remaining_qty + fill.price * fill.quantity) / total;
                }
                if total > 0.0 {
                    pos.entry_fee_per_unit = (pos.entry_fee_per_unit * (total - fill.quantity) + fill.fee) / total;
                }
                pos.quantity += fill.quantity;
                pos.remaining_qty = total;
                warn!("[{}] Extra entry fill {:.4} @ {:.4} merged into open position (now {:.4})",
                    self.pair, fill.quantity, fill.price, total);
            }
            self.clear_pending_entry();
            self.save_position();
            return Ok(Vec::new());
        }
        if tagged_entry || legacy_entry {
            let side = self.pending_entry.unwrap_or(fill.side);
            self.clear_pending_entry();
            let stop_loss = self.calculate_stop_loss(fill.price, side);
            let tp_levels = TrendPosition::calculate_tp_levels(
                fill.price,
                stop_loss,
                self.config.risk_reward_ratio,
                0.0,
                side,
            );
            self.position_initial_risk = match side {
                OrderSide::Buy => fill.price - stop_loss,
                OrderSide::Sell => stop_loss - fill.price,
            }.max(0.0);
            self.position = Some(TrendPosition {
                side, entry_price: fill.price, stop_loss,
                quantity: fill.quantity, remaining_qty: fill.quantity,
                trailing_stop: None, highest_since_entry: fill.price,
                lowest_since_entry: fill.price, tp_levels,
                entry_time: fill.timestamp,
                restored: false,
                // Start the funding clock at entry so the first 8h interval is
                // measured from open, not from epoch (0) — which would charge a
                // full 8h immediately. Restored positions back-fill this in load_position.
                last_funding_time: fill.timestamp,
                entry_fee_per_unit: if fill.quantity > 0.0 { fill.fee / fill.quantity } else { 0.0 },
                fee_rate: if fill.quantity > 0.0 && fill.price > 0.0 { fill.fee / (fill.quantity * fill.price) } else { 0.0 },
            });
            self.save_position();
            self.pending_exit_qty = 0.0;
            self.notify_entry(fill.price, fill.quantity, stop_loss, side);
            return Ok(Vec::new());
        }
        // A fill may exceed the quantity already booked by a reactive exit
        // (for example, an external/manual reduce order); only that excess
        // reconciles against the position here.
        // Correct an exit booked at decision time to its real fill price and fee.
        // Match the fill to its booked exit by client id; untagged fills (legacy
        // / tests) fall back to the oldest open exit on the same side.
        let exit_idx = match fill.client_order_id.as_deref() {
            Some(c) if self.is_exit_cid(c) => self.pending_exits.iter().position(|e| c.ends_with(&e.cid)),
            _ => self.pending_exits.iter().position(|e| e.close_side == fill.side && e.qty_open > 0.0),
        };
        if let Some(i) = exit_idx {
            let full_exit_booked = self.position.is_none();
            let pe = &mut self.pending_exits[i];
            if fill.side == pe.close_side && pe.qty_open > 0.0 {
                let q = fill.quantity.min(pe.qty_open);
                // closing a long sells (+), closing a short buys (−)
                let dir = if pe.close_side == OrderSide::Sell { 1.0 } else { -1.0 };
                let fee_share = if fill.quantity > 0.0 { fill.fee * q / fill.quantity } else { 0.0 };
                let est_fee = pe.fee_rate * pe.px * q;
                let delta = dir * (fill.price - pe.px) * q - (fee_share - est_fee);
                self.realized_pnl += delta;
                pe.qty_open -= q;
                pe.fill_value += fill.price * q;
                // Persist the correction so trades.db (and the realized P&L
                // re-seeded from it at boot) reflect the real exit (audit D5).
                if let Some(row) = pe.row_id {
                    let avg_px = (pe.fill_value + pe.px * pe.qty_open.max(0.0)) / pe.qty_total.max(1e-12);
                    crate::strategy::trade_journal::adjust_unified(row, delta, avg_px, fee_share - est_fee);
                }
                if pe.qty_open <= 1e-12 {
                    self.pending_exits.remove(i);
                }
                if full_exit_booked {
                    // full exit: already booked; nothing left to reconcile
                    self.save_position();
                    return Ok(Vec::new());
                }
            }
        }
        // An exit fill must be on the closing side of the open position. Anything
        // else (no position, or a same-side fill) is not ours to reconcile.
        match &self.position {
            Some(pos) if fill.side == close_side(pos.side) => {}
            _ => {
                warn!("[{}] Ignoring {:?} fill {:.4} @ {:.4} (cid {:?}): not an exit of the open position",
                    self.pair, fill.side, fill.quantity, fill.price, fill.client_order_id);
                return Ok(Vec::new());
            }
        }
        let booked = self.pending_exit_qty.min(fill.quantity);
        self.pending_exit_qty -= booked;
        let unbooked = fill.quantity - booked;
        if unbooked > 0.0 {
            if let Some(mut pos) = self.position.take() {
                pos.remaining_qty -= unbooked;
                if pos.remaining_qty <= 0.0001 { self.position = None; }
                else { self.position = Some(pos); }
            }
        }
        self.save_position();
        Ok(Vec::new())
    }

    async fn on_start(&mut self) -> Result<Vec<OrderRequest>> {
        // Reconstitute cumulative realized P&L from the authoritative journal.
        // The position file is deleted on close, so without this a restart
        // while flat would silently reset realized_pnl to $0 — hiding the
        // engine's real result from /trend's total and from position-sizing
        // capital (calculate_qty uses capital + realized_pnl).
        if true {
            self.realized_pnl = crate::strategy::trade_journal::realized_pnl("trend", &self.pair);
        }
        Ok(Vec::new())
    }
    async fn on_stop(&mut self) -> Result<()> { Ok(()) }

    fn status(&self) -> StrategyStatus {
        // Reference price for direction + mark-to-market: the last LIVE tick
        // price, not the lagging ema_fast. Otherwise "Ready / dir:+1" shows
        // whenever ema_fast > ema_slow, even when the live price has dropped
        // below ema_slow (where on_tick's entry check would skip). Falls back
        // to ema_fast before the first live tick.
        let ref_price = if self.last_price > 0.0 { self.last_price } else { self.ema_fast.value() };
        let (state, details, pnl) = if let Some(pos) = &self.position {
            let unrealized = match pos.side {
                OrderSide::Buy => (ref_price - pos.entry_price) * pos.remaining_qty,
                OrderSide::Sell => (pos.entry_price - ref_price) * pos.remaining_qty,
            };
            let side_str = match pos.side { OrderSide::Buy => "LONG", OrderSide::Sell => "SHORT" };
            let trail_str = match pos.trailing_stop {
                Some(ts) => format!(" | Trail: ${:.2}", ts), None => String::new(),
            };
            let dir_str = match self.direction(ref_price) {
                Direction::Up => "+1", Direction::Down => "-1", Direction::Flat => "0",
            };
            (
                "POSITION".to_string(),
                format!("{} {:.4} @ ${:.2} | SL: ${:.2}{} | ADX: {:.1} | dir: {}\nRealized: ${:.0} | Unrealized: ${:.2}",
                    side_str, pos.remaining_qty, pos.entry_price, pos.stop_loss, trail_str, self.adx.adx(), dir_str,
                    self.realized_pnl, unrealized),
                self.realized_pnl + unrealized,
            )
        } else if !self.indicators_ready() {
            ("WAITING".to_string(), "⏳ All indicators warming up".to_string(), 0.0)
        } else {
            let dir = self.direction(ref_price);
            let scores = self.compute_score(dir, None, 0.0);
            let threshold = if self.config.entry_score_threshold > 0 { self.config.entry_score_threshold } else { 5 };
            let dir_str = match dir { Direction::Up => "+1", Direction::Down => "-1", Direction::Flat => "0" };
            let reason = self.activation_block_reason(ref_price, None, 0.0).unwrap_or_else(|| "Ready".to_string());
            let skips = &self.no_trade;
            let skip_summary = format!(
                "skips w:{} q:{} r:{} p:{} m:{} d:{} a:{} s:{} c:{} n:{} k:{}",
                skips.warmup, skips.no_quote, skips.replay, skips.suppressed, skips.regime,
                skips.direction, skips.adx, skips.score, skips.capital, skips.positions, skips.cooldown
            );
            (
                "WAITING".to_string(),
                format!("Score:{}/9 (A:{} C:{} V:{} M:{} R:{}) need≥{} | dir:{} | ADX={:.1} CHOP={:.0} RSI={:.1} | {} | {} | Realized: ${:.0}",
                    scores.total,
                    scores.adx, scores.chop, scores.volume, scores.macd, scores.rsi,
                    threshold,
                    dir_str,
                    self.adx.adx(), self.choppiness.value(), self.rsi.value(), reason,
                    skip_summary,
                    self.realized_pnl),
                self.realized_pnl,
            )
        };
        StrategyStatus { name: self.name().to_string(), pair: self.pair.clone(), state, pnl, open_orders: 0, details }
    }

    fn current_capital(&self) -> f64 { self.config.capital + self.realized_pnl }
    fn initial_capital(&self) -> f64 { self.initial_capital }
}

/// The order side to ENTER with for a given EMA direction: Buy on Up, Sell on
/// Down (and Sell for the unreachable Flat case — `should_activate` filters it).
/// Extracted so the entry-side decision is unit-testable independent of on_tick.
fn entry_side_for(dir: Direction) -> OrderSide {
    match dir { Direction::Up => OrderSide::Buy, Direction::Down | Direction::Flat => OrderSide::Sell }
}

/// The order side that CLOSES a position of the given side: Sell closes a long,
/// Buy covers a short.
fn close_side(side: OrderSide) -> OrderSide {
    match side { OrderSide::Buy => OrderSide::Sell, OrderSide::Sell => OrderSide::Buy }
}

/// Realized PnL of a closed slice, sign-correct for both long and short.
/// Long: (exit-entry)·qty. Short: (entry-exit)·qty.
/// Exit P&L net of the entry fee share and an estimated exit fee (same fee
/// rate as the entry fill). Corrected to the real fill on the exit fill.
/// Realized R: P&L over the ORIGINAL risk (qty × |entry − initial stop|).
/// Falls back to the current stop only when the initial risk is unknown.
fn realized_r(pnl: f64, qty: f64, initial_unit_risk: f64, entry: f64, current_stop: f64) -> Option<f64> {
    let unit = if initial_unit_risk > 0.0 { initial_unit_risk } else { (entry - current_stop).abs() };
    let risk = unit * qty;
    if risk > 0.0 { Some(pnl / risk) } else { None }
}

fn net_trade_pnl(side: OrderSide, entry_price: f64, exit_price: f64, qty: f64,
                 entry_fee_per_unit: f64, fee_rate: f64) -> f64 {
    trade_pnl(side, entry_price, exit_price, qty) - entry_fee_per_unit * qty - fee_rate * exit_price * qty
}

fn trade_pnl(side: OrderSide, entry_price: f64, exit_price: f64, qty: f64) -> f64 {
    match side {
        OrderSide::Buy => (exit_price - entry_price) * qty,
        OrderSide::Sell => (entry_price - exit_price) * qty,
    }
}

/// Has the hard stop been touched? Long stops below entry (price falls into it);
/// short stops above entry (price rises into it).
///
/// After the exit redesign, the merged breakeven+trail block inlines this check
/// (it needs `effective_stop = max(stop, trail)` for longs, not just stop), so
/// `stop_hit` is no longer called from `on_tick`. Retained for the unit test
/// `stop_and_tp_hit_conditions_are_side_aware` and as documentation of the
/// direction-aware comparison convention shared with `tp_hit` below.
#[cfg(test)]
fn stop_hit(side: OrderSide, price: f64, stop: f64) -> bool {
    match side { OrderSide::Buy => price <= stop, OrderSide::Sell => price >= stop }
}

/// Has a take-profit level been reached? Long TPs above entry (price rises to
/// it); short TPs below entry (price falls to it).
fn tp_hit(side: OrderSide, price: f64, tp: f64) -> bool {
    match side { OrderSide::Buy => price >= tp, OrderSide::Sell => price <= tp }
}

/// Order type + price for a reduce-only exit: always Market.
///
/// Exits used to be a Limit at the current price for longs. Exit P&L is booked
/// when the exit is decided, so a limit that missed (price ticked away, or the
/// paper 5 s fill cooldown held it) left the coins in the book while the journal
/// showed the trade closed — booked profit that never happened plus orphaned
/// inventory. A Market exit always fills (taker fee + slippage), which is the
/// honest model and keeps the book consistent with the strategy's bookkeeping.
/// (Shorts with a perp source were already Market for the perp/spot reason.)
fn exit_order_req(_perp_attached: bool, _side: OrderSide, _current_price: f64) -> (OrderTypeReq, Option<f64>) {
    (OrderTypeReq::Market, None)
}

/// Hold time in minutes from two millisecond timestamps. 0 if either is unset.
///
/// Timestamps here are ms (Binance/chrono epoch-ms). The previous code divided by
/// 60, inflating durations 1000× — a 6-hour ETH hold logged as ~250 "days" in
/// trades.db. MR and swing already divide by 60_000; this brings trend in line.
fn duration_minutes(now_ts: i64, entry_time: i64) -> i64 {
    if now_ts > 0 && entry_time > 0 {
        ((now_ts - entry_time) / 60_000).max(0)
    } else {
        0
    }
}

/// Telegram message for a trend ENTRY (position open). Extracted so the format
/// is unit-testable without a network send.
fn trend_entry_message(pair: &str, side: OrderSide, entry_price: f64, qty: f64, stop_loss: f64) -> String {
    let (emoji, verb) = match side { OrderSide::Buy => ("🚀", "Buy"), OrderSide::Sell => ("🔻", "Short") };
    format!(
        "{} Trend ENTRY {} | {} @ ${:.2} | Qty {:.4} | Stop ${:.2}",
        emoji, pair, verb, entry_price, qty, stop_loss
    )
}

/// Telegram message for a trend EXIT. Losses are loud (🛑 LOSS) and carry the
/// engine's running realized P&L so each alert is self-explanatory. Extracted
/// so the format is unit-testable without a network send.
fn trend_exit_message(pair: &str, reason: &str, exit_price: f64, pnl: f64, running_pnl: f64) -> String {
    let marker = if pnl < 0.0 { "🛑 LOSS Trend" } else { "📈 Trend" };
    format!(
        "{} {} {} @ ${:.2} | this: ${:+.2} | Trend running: ${:+.2}",
        marker, pair, reason, exit_price, pnl, running_pnl
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Per-process temp dir for trend position files, so tests never write into
    /// (or read stale files from) the real `data/` folder.
    fn test_state_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("trend-tests-{}", std::process::id()));
        std::fs::create_dir_all(&d).ok();
        d
    }

    fn test_trend(pair: &str, config: &TrendConfig, telegram: crate::notifications::TelegramBot) -> TrendStrategy {
        TrendStrategy::new_with_state_dir(pair, config, telegram, test_state_dir().to_str().unwrap())
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Unique per-call pair so a test's `data/{pair}_trend_position.json` can't be
    /// corrupted by a parallel test that saves the same pair's position while this
    /// test reads it via `status()` (the a276226 parallel-flakiness fix pattern).
    fn unique_test_pair(tag: &str) -> String {
        static N: AtomicU64 = AtomicU64::new(0);
        format!("{tag}{}-USDT", N.fetch_add(1, Ordering::SeqCst))
    }

    #[test]
    fn duration_minutes_uses_millisecond_timestamps() {
        let entry = 1_700_000_000_000_i64;
        // 2 hours = 7,200,000 ms.
        assert_eq!(duration_minutes(entry + 7_200_000, entry), 120, "2h hold = 120 min");
        // Unset timestamps → 0, never negative.
        assert_eq!(duration_minutes(0, entry), 0);
        assert_eq!(duration_minutes(entry, 0), 0);
    }

    #[test]
    fn entry_message_flags_a_new_trade_with_price_and_stop() {
        let msg = trend_entry_message("ETH-USDT", OrderSide::Buy, 1795.93, 1.10, 1563.91);
        assert!(msg.contains("ENTRY"), "must flag a new trade: {}", msg);
        assert!(msg.contains("ETH-USDT"), "must name the pair: {}", msg);
        assert!(msg.contains("1795.9"), "must show entry price: {}", msg);
        assert!(msg.contains("1563.9"), "must show stop: {}", msg);
        assert!(msg.contains("Buy"), "long entry says Buy: {}", msg);
    }

    // ── Short-side unit tests (trade_shorts). The math below is the danger zone:
    // a single sign flip inverts P&L or places the stop on the wrong side. ──

    #[test]
    fn entry_side_for_maps_direction_to_order_side() {
        assert_eq!(entry_side_for(Direction::Up), OrderSide::Buy);
        assert_eq!(entry_side_for(Direction::Down), OrderSide::Sell);
    }

    #[test]
    fn close_side_flips_long_and_short() {
        assert_eq!(close_side(OrderSide::Buy), OrderSide::Sell, "close a long by selling");
        assert_eq!(close_side(OrderSide::Sell), OrderSide::Buy, "close a short by buying");
    }

    #[test]
    fn no_trade_counters_include_adx_gate_skips() {
        let mut s = warmed_strategy(false);
        s.pair = format!("ADXGATE-{}-USDT", chrono::Utc::now().timestamp_nanos_opt().unwrap());
        s.position = None;
        s.config.entry_score_threshold = 1;
        s.config.adx_gate_threshold = 1_000.0;
        let price = s.ema_fast.value().max(s.ema_slow.value()) + 1.0;

        let orders = run_tick(&mut s, tick_at(price));
        let st = s.status();

        assert!(orders.is_empty());
        assert!(st.details.contains("a:1"), "details: {}", st.details);
    }

    #[test]
    fn trade_pnl_sign_correct_for_both_sides() {
        // Long: exit above entry is profit.
        assert!((trade_pnl(OrderSide::Buy, 100.0, 110.0, 2.0) - 20.0).abs() < 1e-9);
        // Long: exit below entry is loss.
        assert!((trade_pnl(OrderSide::Buy, 100.0, 90.0, 2.0) - (-20.0)).abs() < 1e-9);
        // Short: exit BELOW entry is profit (sold high, bought low).
        assert!((trade_pnl(OrderSide::Sell, 100.0, 90.0, 2.0) - 20.0).abs() < 1e-9,
            "short profit when price falls: {}", trade_pnl(OrderSide::Sell, 100.0, 90.0, 2.0));
        // Short: exit above entry is loss.
        assert!((trade_pnl(OrderSide::Sell, 100.0, 110.0, 2.0) - (-20.0)).abs() < 1e-9);
    }

    #[test]
    fn stop_and_tp_hit_conditions_are_side_aware() {
        // Long stop (below entry) hit when price falls to it.
        assert!(stop_hit(OrderSide::Buy, 90.0, 95.0));
        assert!(!stop_hit(OrderSide::Buy, 100.0, 95.0));
        // Short stop (above entry) hit when price rises to it.
        assert!(stop_hit(OrderSide::Sell, 110.0, 105.0));
        assert!(!stop_hit(OrderSide::Sell, 100.0, 105.0));
        // Long TP (above) hit when price rises to it.
        assert!(tp_hit(OrderSide::Buy, 110.0, 105.0));
        // Short TP (below) hit when price falls to it.
        assert!(tp_hit(OrderSide::Sell, 90.0, 95.0));
        assert!(!tp_hit(OrderSide::Sell, 100.0, 95.0));
    }

    fn warmed_strategy_pair(pair: &str, trade_shorts: bool) -> TrendStrategy {
        let mut config = base_test_config();
        config.trade_shorts = trade_shorts;
        let tg = crate::notifications::TelegramBot::new("", "");
        let mut s = test_trend(pair, &config, tg);
        for i in 0..260 {
            let p = 100.0 + (i as f64 * 0.01); // gentle drift, keeps ATR modest
            s.update_indicators(&Bar::new(p - 0.5, p + 0.5, p - 0.25, p, 100.0, 0));
        }
        s.last_bar_ts = Some(0);
        s
    }

    fn warmed_strategy(trade_shorts: bool) -> TrendStrategy {
        warmed_strategy_pair("TESTPAIR-USDT", trade_shorts)
    }

    #[test]
    fn waiting_status_reports_adx_gate_when_activation_would_block() {
        let mut s = warmed_strategy_pair(&unique_test_pair("ADXG"), false);
        s.config.entry_score_threshold = 1;
        s.config.adx_gate_threshold = 1_000.0;
        s.last_price = s.ema_fast.value().max(s.ema_slow.value()) + 1.0;

        let st = s.status();

        assert!(st.details.contains("ADX gate"), "details: {}", st.details);
    }

    #[test]
    fn short_stop_loss_is_above_entry_long_stop_below() {
        let s = warmed_strategy(true);
        let atr = s.atr.value();
        assert!(atr > 0.0, "ATR should be warmed: {}", atr);
        // Long stop below entry, short stop above entry, symmetric around entry.
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        let short_stop = s.calculate_stop_loss(100.0, OrderSide::Sell);
        assert!(long_stop < 100.0, "long stop below entry: {}", long_stop);
        assert!(short_stop > 100.0, "SHORT STOP MUST BE ABOVE ENTRY: {}", short_stop);
        // Each stop is exactly 2·ATR from entry (long below, short above).
        assert!((long_stop - (100.0 - 2.0 * atr)).abs() < 1e-6, "long stop = entry − 2·ATR");
        assert!((short_stop - (100.0 + 2.0 * atr)).abs() < 1e-6, "short stop = entry + 2·ATR");
    }

    #[test]
    fn hybrid_tp_levels_are_side_aware_and_have_no_tp3() {
        let s = warmed_strategy(true);
        let short_stop = s.calculate_stop_loss(100.0, OrderSide::Sell); // > 100
        let tps = TrendPosition::calculate_tp_levels(100.0, short_stop, 2.0, 0.10, OrderSide::Sell);
        assert_eq!(tps.len(), 2);
        assert!(tps[0].price < 100.0, "short TP1 below entry: {}", tps[0].price);
        assert!(tps[1].price < tps[0].price, "short TPs descend in profit direction: {:?}", tps);
        let risk = short_stop - 100.0;
        assert!((tps[0].price - (100.0 - risk)).abs() < 1e-6);
        assert!((tps[1].price - (100.0 - risk * 1.5)).abs() < 1e-6);
        assert_eq!((tps[0].close_pct, tps[1].close_pct), (0.33, 0.50));

        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        let ltps = TrendPosition::calculate_tp_levels(100.0, long_stop, 2.0, 0.10, OrderSide::Buy);
        assert_eq!(ltps.len(), 2);
        let long_risk = 100.0 - long_stop;
        assert!((ltps[0].price - (100.0 + long_risk)).abs() < 1e-6);
        assert!((ltps[1].price - (100.0 + long_risk * 1.5)).abs() < 1e-6);
    }

    #[test]
    fn short_quantity_is_positive_with_stop_above_entry() {
        let s = warmed_strategy(true);
        let short_stop = s.calculate_stop_loss(100.0, OrderSide::Sell); // > 100
        let qty = s.calculate_quantity(100.0, short_stop, OrderSide::Sell);
        assert!(qty > 0.0, "short sizing must be positive (stop above entry): {}", qty);
        // Long path unchanged.
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        assert!(s.calculate_quantity(100.0, long_stop, OrderSide::Buy) > 0.0);
    }

    #[test]
    fn short_entry_message_says_short_not_buy() {
        let msg = trend_entry_message("ETH-USDT", OrderSide::Sell, 1795.93, 1.10, 1863.0);
        assert!(msg.contains("ENTRY"), "{}", msg);
        assert!(msg.contains("Short"), "short entry must say Short: {}", msg);
        assert!(!msg.contains("Buy @"), "short entry must not say Buy @: {}", msg);
    }

    #[test]
    fn short_position_stops_out_with_buy_order_and_negative_pnl() {
        let mut s = warmed_strategy(true);
        let short_stop = s.calculate_stop_loss(100.0, OrderSide::Sell); // > 100, e.g. ~102
        // No target has been reached; the initial stop is the only exit before +1R.
        s.position = Some(TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: short_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let realized_before = s.realized_pnl;
        // Price rises ABOVE the short stop → effective_stop hit ( Sell: price>=stop).
        let ctx = tick_at(short_stop + 5.0);
        let orders = run_tick(&mut s, ctx);
        assert!(s.position.is_none(), "stop must close the short");
        assert!(s.realized_pnl < realized_before, "short stopped out at a loss: {}", s.realized_pnl);
        assert_eq!(orders.len(), 1, "exactly one stop-loss exit order");
        assert_eq!(orders[0].side, OrderSide::Buy, "closing a short BUYS to cover (got {:?})", orders[0].side);
        assert!(orders[0].reduce_only, "exit must be reduce_only");
        assert_eq!(orders[0].order_type, OrderTypeReq::Market, "gap-safe Market exit");
    }

    #[test]
    fn short_position_promotes_to_breakeven_at_1r() {
        // A SHORT that reaches +1R promotes stop_loss to entry while the
        // hybrid targets remain available for later partial exits.
        let mut s = warmed_strategy(true);
        let short_stop = s.calculate_stop_loss(100.0, OrderSide::Sell); // > 100
        let risk = short_stop - 100.0;
        s.position = Some(TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: short_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        // Price falls to +1R (entry − risk) → breakeven promotion fires; no exit.
        let ctx = tick_at(100.0 - risk);
        let _ = run_tick(&mut s, ctx);
        let pos = s.position.as_ref().expect("position stays open at +1R");
        assert!((pos.stop_loss - pos.entry_price).abs() < 1e-9,
            "SHORT +1R: stop_loss must be promoted to breakeven (entry): got stop={}",
            pos.stop_loss);
        assert!(pos.trailing_stop.is_some(), "trail initialized after +1R");
    }

    // ── Exit-redesign tests (let winners run: breakeven @ +1R + Chandelier trail) ──

    #[test]
    fn breakeven_promoted_when_position_reaches_1r() {
        // LONG: entry 100, stop entry−2·ATR. Push price to entry+risk → promote.
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        let risk = 100.0 - long_stop;
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let ctx = tick_at(100.0 + risk);
        let _ = run_tick(&mut s, ctx);
        let pos = s.position.as_ref().expect("position stays open at +1R");
        assert!((pos.stop_loss - pos.entry_price).abs() < 1e-9,
            "LONG +1R: stop_loss promoted to breakeven (entry): got stop={}", pos.stop_loss);
    }

    #[test]
    fn breakeven_not_promoted_before_1r() {
        // LONG: push price to +0.5R (half of the +1R threshold) → no promotion.
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        let risk = 100.0 - long_stop;
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let ctx = tick_at(100.0 + risk * 0.5);
        let _ = run_tick(&mut s, ctx);
        let pos = s.position.as_ref().expect("position stays open before +1R");
        assert!((pos.stop_loss - long_stop).abs() < 1e-9,
            "stop_loss unchanged before +1R: got {} expected {}", pos.stop_loss, long_stop);
    }

    #[test]
    fn trailing_stop_exits_full_quantity() {
        // LONG: push price up (ratchet trail), then reverse below trail → exit
        // fires on the FULL remaining qty after any target partials.
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        // 1) Up move ratchets the trail above entry; no exit (price > trail).
        let _ = run_tick(&mut s, tick_at(110.0));
        assert!(s.position.is_some(), "no exit on the up move");
        let trail_after_up = s.position.as_ref().unwrap()
            .trailing_stop.expect("trail set after up move");
        assert!(trail_after_up > 100.0,
            "trail ratcheted above entry after up move: got {}", trail_after_up);
        // 2) Reverse below the trail → trailing-stop exit fires, full quantity.
        let orders = run_tick(&mut s, tick_at(trail_after_up - 1.0));
        assert!(s.position.is_none(), "trailing stop closed the position");
        assert_eq!(orders.len(), 1, "exactly one exit order");
        assert!((orders[0].quantity - 2.0).abs() < 1e-9,
            "full remaining quantity exited (no partial TP ahead of trail): got {}",
            orders[0].quantity);
        assert_eq!(orders[0].side, OrderSide::Sell, "long close sells");
        assert!(orders[0].reduce_only, "exit is reduce_only");
    }

    #[test]
    fn stop_loss_exits_before_breakeven() {
        // LONG: price drops to the initial stop (before any +1R move) → merged
        // block fires with effective_stop = stop_loss (the tighter one pre-trail).
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let ctx = tick_at(long_stop);
        let orders = run_tick(&mut s, ctx);
        assert!(s.position.is_none(), "initial stop must close the position");
        assert_eq!(orders.len(), 1, "exactly one exit order");
        assert_eq!(orders[0].side, OrderSide::Sell, "long close sells");
        assert!(orders[0].reduce_only, "exit is reduce_only");
        assert_eq!(orders[0].order_type, OrderTypeReq::Market, "gap-safe Market exit");
        assert!((orders[0].quantity - 2.0).abs() < 1e-9, "full quantity exited");
    }

    /// Dec 2026 audit D2: after a stop-out, no new entry until a later bar
    /// has closed (the conditions often still pass on the very next tick).
    #[test]
    fn no_reentry_until_a_new_bar_after_stop_out() {
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let _ = run_tick(&mut s, tick_at(long_stop));
        assert!(s.position.is_none(), "stopped out");
        assert!(s.in_stop_cooldown(), "cooldown armed by the stop-out");

        let orders = run_tick(&mut s, tick_at(100.0));
        assert!(orders.is_empty(), "no re-entry on the next tick");
        assert!(s.no_trade.cooldown >= 1, "skip counted as cooldown");

        s.last_bar_ts = Some(s.last_bar_ts.unwrap_or(0) + 3_600_000);
        assert!(!s.in_stop_cooldown(), "a newer closed bar lifts the cooldown");
    }

    /// Dec 2026 audit D8: a stop exit whose order is dropped (vetoed under the
    /// $5 minimum, rejected as a naked sell…) must not stay booked as a sale.
    #[test]
    fn dropped_exit_is_reversed_and_position_restored() {
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        s.realized_pnl = 0.0;
        let orders = run_tick(&mut s, tick_at(long_stop));
        assert!(s.position.is_none());
        assert!(s.realized_pnl < 0.0, "stop booked a loss");
        let cid = orders[0].client_order_id.clone().expect("exit carries its own id");
        assert!(cid.starts_with("trend_") && cid.contains("_exit_"), "{}", cid);

        s.on_order_dropped(&cid);
        assert!(s.realized_pnl.abs() < 1e-9, "booking reversed: {}", s.realized_pnl);
        let pos = s.position.as_ref().expect("position restored");
        assert!((pos.remaining_qty - 2.0).abs() < 1e-9);
        assert!(s.pending_exits.is_empty());
    }

    /// Dec 2026 audit D5: two exits in flight each keep their own booked price;
    /// a fill tagged with an exit id corrects exactly that exit.
    #[test]
    fn overlapping_exits_keep_their_own_booked_price() {
        let mut s = warmed_strategy(false);
        let restore = TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: 95.0,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 0, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        };
        s.realized_pnl = 0.0;
        let a = s.arm_exit(restore.clone(), 110.0, 1.0, 10.0, None);
        let b = s.arm_exit(restore, 105.0, 1.0, 5.0, None);
        s.realized_pnl = 15.0;
        // b fills first, 1 below its booked 105.
        run_fill(&mut s, entry_fill(Some(&format!("owner:2#{b}")), OrderSide::Sell, 104.0, 1.0));
        assert!((s.realized_pnl - 14.0).abs() < 1e-9, "corrected against b's price: {}", s.realized_pnl);
        assert_eq!(s.pending_exits.len(), 1);
        assert_eq!(s.pending_exits[0].cid, a);
    }

    /// Dec 2026 audit D10: the position file is replaced atomically (no torn
    /// file, no leftover temp) and an unchanged position is not rewritten.
    #[test]
    fn position_file_written_atomically_and_only_on_change() {
        let tmp = tempfile::tempdir().unwrap();
        let tg = crate::notifications::TelegramBot::new("", "");
        let mut s = TrendStrategy::new_with_state_dir("ATOM-USDT", &base_test_config(), tg, tmp.path().to_str().unwrap());
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 10.0, stop_loss: 9.0,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 10.0, lowest_since_entry: 10.0, tp_levels: vec![],
            entry_time: 0, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        s.save_position();
        let path = s.position_file_path();
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists(), "no temp file left behind");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        s.save_position();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime, "unchanged → not rewritten");
        s.position.as_mut().unwrap().trailing_stop = Some(9.5);
        s.save_position();
        assert!(std::fs::read_to_string(&path).unwrap().contains("9.5"));
        s.position = None;
        s.save_position();
        assert!(!path.exists(), "flat → file removed");
    }

    /// Dec 2026 audit D11: after the breakeven move the stop equals the entry;
    /// R must still be measured against the original risk.
    #[test]
    fn r_multiple_uses_original_risk_after_breakeven() {
        // entry 100, initial stop 95 (risk 5/unit), stop now at breakeven (100).
        assert_eq!(realized_r(20.0, 2.0, 5.0, 100.0, 100.0), Some(2.0));
        assert_eq!(realized_r(20.0, 2.0, 0.0, 100.0, 100.0), None, "unknown risk and zero distance");
        assert_eq!(realized_r(-10.0, 2.0, 0.0, 100.0, 95.0), Some(-1.0), "fallback to current stop");
    }

    // ── helpers for the on_tick flow tests above ──

    fn registry_with(pairs: &[&str]) -> std::sync::Arc<parking_lot::Mutex<std::collections::HashSet<String>>> {
        std::sync::Arc::new(parking_lot::Mutex::new(pairs.iter().map(|p| p.to_string()).collect()))
    }

    #[test]
    fn max_positions_blocks_a_new_pair_when_other_pairs_fill_the_slots() {
        let mut cfg = base_test_config();
        cfg.max_positions = 2;
        let reg = registry_with(&["BNB-USDT", "XRP-USDT"]);
        let doge = test_trend("DOGE-USDT", &cfg, TelegramBot::new("", ""))
            .with_position_registry(reg.clone());
        assert!(doge.position_slots_full(), "2 of 2 slots held by other pairs");
        let bnb = test_trend("BNB-USDT", &cfg, TelegramBot::new("", ""))
            .with_position_registry(reg);
        assert!(!bnb.position_slots_full(), "a pair's own slot never blocks it");
    }

    #[test]
    fn max_positions_zero_means_unlimited() {
        let cfg = base_test_config(); // max_positions defaults to 0
        let s = test_trend("DOGE-USDT", &cfg, TelegramBot::new("", ""))
            .with_position_registry(registry_with(&["A", "B", "C", "D"]));
        assert!(!s.position_slots_full());
    }

    #[test]
    fn pending_entry_holds_a_slot_until_cleared() {
        let mut cfg = base_test_config();
        cfg.max_positions = 1;
        let reg = registry_with(&[]);
        let mut a = test_trend("BNB-USDT", &cfg, TelegramBot::new("", ""))
            .with_position_registry(reg.clone());
        let b = test_trend("XRP-USDT", &cfg, TelegramBot::new("", ""))
            .with_position_registry(reg.clone());
        a.pending_entry = Some(OrderSide::Buy); // entry order placed, not yet filled
        a.sync_position_slot();
        assert!(b.position_slots_full(), "a pending entry already uses the only slot");
        a.pending_entry = None;
        a.sync_position_slot();
        assert!(!b.position_slots_full(), "slot released once the entry is gone");
    }

    #[test]
    fn config_clone_keeps_every_field() {
        let mut cfg = base_test_config();
        cfg.max_positions = 3;
        let s = test_trend("BNB-USDT", &cfg, TelegramBot::new("", ""));
        assert_eq!(s.config.max_positions, 3);
    }

    fn base_test_config() -> crate::config::TrendConfig {
        crate::config::TrendConfig {
            ema_fast: 20, ema_slow: 50, ema_trend: 200, rsi_period: 14,
            rsi_min: 40.0, rsi_max: 80.0, min_signal_score: 3, confirmation_ticks: 2,
            risk_reward_ratio: 2.0, capital: 10000.0, risk_per_trade_pct: 2.0,
            max_position_pct: 25.0, trailing_stop_atr_mult: 2.5,
            exit_signal_threshold: 2, sl_buffer_pct: 0.2,
            adx_gate_threshold: 25.0, adx_exit_threshold: 20.0, choppiness_threshold: 38.0,
            volume_ratio_threshold: 1.2, entry_score_threshold: 5, rsi_long_max: 65.0,
            rsi_short_min: 35.0, trade_shorts: false,
            perp_mark_source: None, funding_accrual: false,
            regime_gate: false, min_regime_confidence: 0.55,
            enabled_pairs: Vec::new(),
            max_positions: 0,
            enabled: None,
        }
    }

    fn tick_at(price: f64) -> TickContext {
        use crate::connector::types::OrderBook;
        let ob = OrderBook {
            symbol: "TESTPAIR-USDT".to_string(),
            bids: vec![(price - 0.5, 10.0)],
            asks: vec![(price + 0.5, 10.0)],
            timestamp: 1_700_000_001_000,
        };
        TickContext {
            order_book: ob,
            recent_bars: Vec::new(),
            balances: std::collections::HashMap::new(),
            open_orders: Vec::new(),
            regime: None,
            regime_confidence: 0.0,
            regime_model_version: None,
            regime_artifact_sha256: None,
            regime_feature_contract_hash: None,
            regime_age_ms: None,
            router_mode: None,
            router_action: None,
            router_engine: None,
            router_size_mult: None,
            timestamp: 1_700_000_001_000,
            capital: None,
            replay: false,
        }
    }

    fn run_tick(s: &mut TrendStrategy, ctx: TickContext) -> Vec<OrderRequest> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(s.on_tick(&ctx)).unwrap()
    }

    fn tick_at_replay(price: f64) -> TickContext {
        let mut c = tick_at(price);
        c.replay = true;
        c
    }

    fn tick_at_regime(price: f64, regime: MarketRegime, conf: f64) -> TickContext {
        let mut c = tick_at(price);
        c.regime = Some(regime);
        c.regime_confidence = conf;
        c
    }

    /// Strong smooth uptrend with entry gates lowered so should_activate fires.
    /// (We're testing the *replay* gate, not the entry conditions — so make
    /// entry deterministic.) Proves replay suppresses an entry live would take.
    fn uptrend_strategy() -> TrendStrategy {
        let mut config = base_test_config();
        config.entry_score_threshold = 1;
        config.adx_gate_threshold = 0.1; // effectively disable ADX gate for the test
        let tg = crate::notifications::TelegramBot::new("", "");
        let mut s = test_trend("TESTPAIR-USDT", &config, tg);
        for i in 0..260 {
            let p = 100.0 * 1.005_f64.powi(i as i32); // smooth compounding uptrend
            s.update_indicators(&Bar::new(p * 0.999, p * 1.001, p * 0.9985, p, 100.0, 0));
        }
        s.last_bar_ts = Some(0);
        s.position = None; // ignore any stale position file loaded by new()
        s
    }

    #[test]
    fn replay_tick_suppresses_entry_that_live_tick_takes() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |orders: &[OrderRequest]| orders.iter().any(|o| !o.reduce_only);

        let mut live = uptrend_strategy();
        let live_orders = run_tick(&mut live, tick_at(last));
        assert!(is_entry(&live_orders),
            "live tick should place an entry order (setup must trigger entry for this test to mean anything)");

        let mut rep = uptrend_strategy();
        let rep_orders = run_tick(&mut rep, tick_at_replay(last));
        assert!(!is_entry(&rep_orders), "replay tick must NOT place an entry order (ghost-entry guard)");
    }

    #[test]
    fn trend_exit_message_loss_is_loud_with_running_total() {
        let msg = trend_exit_message("ETH-USDT", "stop_loss", 1800.0, -259.25, -472.20);
        assert!(msg.starts_with("🛑 LOSS Trend ETH-USDT stop_loss"), "got: {msg}");
        assert!(msg.contains("$-259.25"), "should show this trade pnl: {msg}");
        assert!(msg.contains("Trend running: $-472.20"), "should show running total: {msg}");
    }

    #[test]
    fn trend_exit_message_win_is_rocket_no_loss_marker() {
        let msg = trend_exit_message("BNB-USDT", "tp1", 614.5, 30.02, 93.49);
        assert!(msg.starts_with("📈 Trend BNB-USDT tp1"), "got: {msg}");
        assert!(!msg.contains("LOSS"), "wins must not be marked LOSS: {msg}");
        assert!(msg.contains("Trend running: $+93.49"), "should show running total: {msg}");
    }

    #[test]
    fn short_unrealized_uses_perp_mark_not_spot() {
        use crate::connector::perp_price::FakePerp;
        // warmed_strategy(true) builds a short-enabled strategy around price ~100.
        // Attach a FakePerp returning mark 50; inject a SHORT at entry 100.
        let mut s = warmed_strategy(true)
            .with_perp(std::sync::Arc::new(FakePerp { mark: 50.0, funding: 0.0 }));
        s.position = Some(TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: 110.0,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        // Spot mid is 100 here; the perp override must force current_price to 50.
        let _ = run_tick(&mut s, tick_at(100.0));
        let st = s.status();
        // Unrealized at perp mark 50: (entry 100 - 50) * 1 = +50. Spot (100) would be 0.
        assert!(st.details.contains("Unrealized: $50.00"),
            "short must be marked at perp 50, not spot 100: {}", st.details);
    }

    /// Exit-redesign regression: a SHORT trailing/breakeven exit whose
    /// effective_stop is hit at the perp mark (perp ABOVE the trail) must push
    /// a Market order, not a Limit at the perp price. A Limit at the perp price
    /// would misfire against the paper fill engine, which gates Buy-to-cover on
    /// `spot_mid <= limit_price` (false when perp > spot). The merged exit block
    /// hardcodes Market for this reason.
    #[test]
    fn short_trailing_exit_with_perp_is_market_not_limit() {
        use crate::connector::perp_price::FakePerp;
        // Spot via tick_at(100). Perp mark 95 — divergent, ABOVE the trail.
        let mut s = warmed_strategy(true)
            .with_perp(std::sync::Arc::new(FakePerp { mark: 95.0, funding: 0.0 }));
        // SHORT already at breakeven (stop_loss == entry), trail ratcheted to 93
        // after price earlier visited 90 (captured by lowest_since_entry). With
        // perp mark 95 >= trail 93, the trailing stop fires.
        s.position = Some(TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: 100.0, // breakeven
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: Some(93.0),
            highest_since_entry: 100.0, lowest_since_entry: 90.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 1_700_000_001_000, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let orders = run_tick(&mut s, tick_at(100.0));
        // current_price = 95 (perp override for SHORT).
        // trail = lowest(90) + 3·ATR(≈1) = 93. prev=93 → stays 93.
        // effective_stop = min(stop=100, trail=93) = 93. hit(Sell): 95>=93 → TRUE.
        assert!(orders.iter().any(|o| o.reduce_only && o.side == OrderSide::Buy),
            "expected a buy-to-cover exit order: {:?}", orders);
        for o in &orders {
            if o.reduce_only && o.side == OrderSide::Buy {
                assert_eq!(o.order_type, OrderTypeReq::Market,
                    "SHORT trailing exit must be Market (gap-safe), not Limit at perp: {:?}", o.order_type);
                assert!(o.price.is_none(), "Market exit carries no price: {:?}", o.price);
            }
        }
    }

    /// Exit-redesign control: a LONG stop / trailing exit (no perp attached)
    /// now also uses Market (gap-safe) under the merged exit block. The old
    /// design used Limit-at-spot for longs; the redesign unifies on Market so
    /// trailing stops can't miss on a fast reversal.
    #[test]
    fn long_stop_exit_without_perp_is_market_not_limit() {
        let mut s = warmed_strategy(false); // no perp, longs only
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy); // < 100
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 1_700_000_001_000, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        // Price drops below the initial stop → merged block fires a Market exit.
        let ctx = tick_at(long_stop - 1.0);
        let orders = run_tick(&mut s, ctx);
        assert!(orders.iter().any(|o| o.reduce_only && o.side == OrderSide::Sell
            && o.order_type == OrderTypeReq::Market
            && o.price.is_none()),
            "long stop exit must be Market (gap-safe) under the merged block: {:?}", orders);
    }

    /// Finding 2 regression: a position restored from disk with last_funding_time: 0
    /// (an old state file from before the field existed) and a recent entry_time
    /// must NOT accrue a full 8h funding on the first post-restart tick — only
    /// after 8h have actually elapsed since entry. The fix back-fills
    /// last_funding_time = entry_time in load_position.
    #[test]
    fn restored_short_with_zero_last_funding_no_immediate_accrual() {
        use crate::connector::perp_price::FakePerp;
        // Serialize a legacy-style state via the real structs but then strip the
        // last_funding_time key from the JSON to emulate an old state file.
        let pos = TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: 110.0,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        };
        let mut v = serde_json::to_value(&TrendPositionState {
            position: pos, realized_pnl: 0.0, pending_exit_qty: 0.0, initial_risk: 0.0,
            regime_attribution: None,
        }).unwrap();
        // Remove the key so serde's default (0) kicks in on load — exactly the
        // legacy-file scenario this fix guards against. (as_mut Object remove,
        // since `take()` would leave an explicit null which serde_default ignores.)
        if let Some(obj) = v["position"].as_object_mut() {
            obj.remove("last_funding_time");
        }
        let state_json = v.to_string();

        // Use a dedicated pair name so parallel sibling tests using warmed_strategy
        // (which save_position() into data/TESTPAIR_USDT_trend_position.json on
        // every run_tick) can't race this test's write→load window. The position
        // file path is derived from pair, so a unique pair = a unique file.
        let path = test_state_dir().join("TESTRESTOR_USDT_trend_position.json");
        std::fs::write(&path, state_json).unwrap();

        let config = {
            let mut c = base_test_config();
            c.trade_shorts = true;
            c.funding_accrual = true;
            c
        };
        let tg = crate::notifications::TelegramBot::new("", "");
        // new() calls load_position, which must back-fill last_funding_time.
        let mut s = test_trend("TESTRESTOR-USDT", &config, tg)
            .with_perp(std::sync::Arc::new(FakePerp { mark: 100.0, funding: 0.0001 }));
        let _ = std::fs::remove_file(&path); // clean up the temp state file

        // Back-fill happened on load:
        assert_eq!(s.position.as_ref().unwrap().last_funding_time, 1_700_000_000_000,
            "load_position back-fills last_funding_time to entry_time for legacy files");
        // Warm indicators so on_tick proceeds past the ready gate.
        for i in 0..260 {
            let p = 100.0 + (i as f64 * 0.01);
            s.update_indicators(&Bar::new(p - 0.5, p + 0.5, p - 0.25, p, 100.0, 0));
        }
        s.last_bar_ts = Some(0);

        let before = s.realized_pnl;
        let _ = run_tick(&mut s, tick_at(100.0));
        // Only 1s elapsed since entry — must NOT accrue a full 8h funding.
        assert!((s.realized_pnl - before).abs() < 1e-9,
            "no funding accrual expected on first tick after restart: delta={}",
            s.realized_pnl - before);
    }

    #[test]
    fn funding_accrues_negatively_for_short_on_positive_rate() {
        use crate::connector::perp_price::FakePerp;
        let mut s = warmed_strategy(true)
            .with_perp(std::sync::Arc::new(FakePerp { mark: 100.0, funding: 0.0001 }));
        s.config.funding_accrual = true; // test module can mutate private fields
        s.position = Some(TrendPosition {
            side: OrderSide::Sell, entry_price: 100.0, stop_loss: 110.0,
            quantity: 1.0, remaining_qty: 1.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let before = s.realized_pnl;
        let _ = run_tick(&mut s, tick_at(100.0));
        // Positive funding 0.0001 on notional 100*1 = -0.01 to a short.
        assert!((s.realized_pnl - before - (-0.01)).abs() < 1e-9,
            "realized_pnl should drop by 0.01: before={} after={}", before, s.realized_pnl);
        // last_funding_time advanced to the tick's ms timestamp; won't re-fire next tick.
        assert_eq!(s.position.as_ref().unwrap().last_funding_time, 1_700_000_001_000);
    }

    // ── C1/C2: set_paused + force_flat (routing layer pause / go-flat) ──

    /// C1: set_paused(true) must suppress an entry that a live (unpaused) tick
    /// would take. Mirrors the replay-suppression test's shape.
    #[test]
    fn set_paused_suppresses_entry_that_live_tick_takes() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |orders: &[OrderRequest]| orders.iter().any(|o| !o.reduce_only);

        let mut live = uptrend_strategy();
        let live_orders = run_tick(&mut live, tick_at(last));
        assert!(is_entry(&live_orders),
            "live tick should place an entry order (setup must trigger entry for this test to mean anything)");

        let mut paused = uptrend_strategy();
        paused.set_paused(true);
        let paused_orders = run_tick(&mut paused, tick_at(last));
        assert!(!is_entry(&paused_orders), "paused tick must NOT place an entry order");
        assert!(paused.entries_suppressed, "entries_suppressed flag stays set after a paused tick");

        // Resuming re-enables entries.
        paused.set_paused(false);
        let resumed_orders = run_tick(&mut paused, tick_at(last));
        assert!(is_entry(&resumed_orders), "after set_paused(false) entries resume");
    }

    // ── ML regime gate (entries only, never management) ──

    #[test]
    fn regime_gate_off_allows_entry_regardless_of_regime() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = false;
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Ranging, 0.95));
        assert!(is_entry(&orders), "gate OFF → entry taken even in high-conf Ranging");
    }

    #[test]
    fn regime_gate_trending_allows_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Trending, 0.9));
        assert!(is_entry(&orders), "Trending is the trend-follower's regime → enter");
    }

    #[test]
    fn strong_confirmed_trend_requires_ml_confidence_and_adx() {
        // The anti-whipsaw guard: relaxation fires ONLY with both high ML
        // confidence AND real trend strength (ADX). This is what stops a repeat
        // of the ETH −$1,243 whipsaw — a weak "trending" label in chop never relaxes.
        assert!(strong_confirmed_trend(Some(MarketRegime::Trending), 0.9, 30.0));
        assert!(!strong_confirmed_trend(Some(MarketRegime::Trending), 0.7, 30.0), "low conf → no relax");
        assert!(!strong_confirmed_trend(Some(MarketRegime::Trending), 0.9, 20.0), "weak ADX → no relax (anti-whipsaw)");
        assert!(!strong_confirmed_trend(Some(MarketRegime::Ranging), 0.9, 30.0));
        assert!(!strong_confirmed_trend(None, 0.9, 30.0), "no regime → no relax");
    }

    #[test]
    fn effective_thresholds_relax_only_in_strong_confirmed_trend() {
        // RSI entry cap: 65 → 72 (chase confirmed momentum), else unchanged.
        assert_eq!(effective_rsi_long_max(65.0, true), 72.0);
        assert_eq!(effective_rsi_long_max(65.0, false), 65.0);
        // Chandelier trail: 2.0 → 2.5 (survive pullbacks), else unchanged.
        assert_eq!(effective_trailing_mult(2.0, true), 2.5);
        assert_eq!(effective_trailing_mult(2.0, false), 2.0);
    }

    #[test]
    fn regime_gate_ranging_high_conf_blocks_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        s.config.min_regime_confidence = 0.55;
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Ranging, 0.8));
        assert!(!is_entry(&orders), "high-conf Ranging must block new entry");
    }

    #[test]
    fn regime_gate_ranging_low_conf_allows_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        s.config.min_regime_confidence = 0.55;
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Ranging, 0.4));
        assert!(is_entry(&orders), "low-conf Ranging falls back to TA → entry");
    }

    #[test]
    fn regime_gate_danger_high_conf_blocks_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        s.config.min_regime_confidence = 0.55;
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Danger, 0.7));
        assert!(!is_entry(&orders), "high-conf Danger must block new entry");
    }

    #[test]
    fn regime_gate_none_regime_allows_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let is_entry = |o: &[OrderRequest]| o.iter().any(|x| !x.reduce_only);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        let orders = run_tick(&mut s, tick_at(last));
        assert!(is_entry(&orders), "regime=None → TA decides → entry (back-compat)");
    }

    #[test]
    fn regime_gate_does_not_suppress_management_of_open_position() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        s.config.regime_gate = true;
        s.config.min_regime_confidence = 0.55;
        let stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let orders = run_tick(&mut s, tick_at_regime(last, MarketRegime::Ranging, 0.8));
        assert!(orders.iter().all(|o| o.reduce_only),
            "no new (non-reduce-only) entry while regime blocks");
        assert!(s.position.is_some(),
            "open position is not closed just because regime is Ranging");
    }

    /// C2: force_flat() on an open position emits a Market reduce-only close,
    /// books P&L, clears the position, and suppresses re-entry.
    #[test]
    fn force_flat_closes_open_position_and_suppresses_reentry() {
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy);
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let realized_before = s.realized_pnl;

        s.force_flat();
        assert!(s.entries_suppressed, "force_flat sets entries_suppressed");

        // Tick at a price above entry → close realizes a profit (long).
        let orders = run_tick(&mut s, tick_at(110.0));
        assert!(s.position.is_none(), "position cleared by force_flat");
        assert!(s.realized_pnl > realized_before, "force_flat booked P&L: {}", s.realized_pnl);
        assert_eq!(orders.len(), 1, "one Market close order");
        assert_eq!(orders[0].side, OrderSide::Sell, "closing a long sells");
        assert!(orders[0].reduce_only, "close is reduce_only");
        assert_eq!(orders[0].order_type, OrderTypeReq::Market, "gap-safe Market close");
        assert!((orders[0].quantity - 2.0).abs() < 1e-9, "closes full remaining qty");

        // A second tick at an entry-triggering price must NOT re-enter.
        let last = 100.0 * 1.005_f64.powi(259);
        let orders2 = run_tick(&mut s, tick_at(last));
        assert!(orders2.iter().all(|o| o.reduce_only), "no new entry while suppressed");
    }

    /// REGRESSION (re-review fix2): set_paused(true) must NOT close an open
    /// position — it suppresses NEW entries only. The full management path
    /// (funding, breakeven promotion, trailing ratchet, TP ladder) must keep
    /// running so a paused engine can let winners run / cut losers via its own
    /// exits. Bug: the unified `entries_suppressed` flag was the force-close
    /// gate, so set_paused(true) closed the position at market on the next tick.
    /// Fix: split into entries_suppressed (entry gate) + force_close_pending
    /// (close gate); set_paused sets only the former.
    #[test]
    fn set_paused_does_not_force_close_open_position() {
        let mut s = warmed_strategy(false);
        let long_stop = s.calculate_stop_loss(100.0, OrderSide::Buy); // < 100
        let risk = 100.0 - long_stop; // = 2·ATR
        s.position = Some(TrendPosition {
            side: OrderSide::Buy, entry_price: 100.0, stop_loss: long_stop,
            quantity: 2.0, remaining_qty: 2.0, trailing_stop: None,
            highest_since_entry: 100.0, lowest_since_entry: 100.0, tp_levels: vec![],
            entry_time: 1_700_000_000_000, restored: false, last_funding_time: 0, entry_fee_per_unit: 0.0, fee_rate: 0.0,
        });
        let realized_before = s.realized_pnl;

        s.set_paused(true);
        assert!(s.entries_suppressed, "paused suppresses entries");
        assert!(!s.force_close_pending, "set_paused does NOT arm force-close");

        // Tick at +1R (entry + risk). Bug would force-close here, booking +4·ATR
        // P&L and returning before management. Fix: breakeven promotion fires,
        // trailing stop initializes, position stays open.
        let ctx = tick_at(100.0 + risk);
        let orders = run_tick(&mut s, ctx);

        assert!(s.position.is_some(), "paused must NOT close the open position (regression)");
        assert_eq!(s.realized_pnl, realized_before,
            "no P&L booked on a paused-non-flat tick: got {}",
            s.realized_pnl - realized_before);
        let pos = s.position.as_ref().expect("position still open");
        assert!(pos.trailing_stop.is_some(),
            "trailing-stop management ran while paused (paused-but-managing)");
        assert!((pos.stop_loss - pos.entry_price).abs() < 1e-9,
            "breakeven promotion fired at +1R: stop={}, entry={}",
            pos.stop_loss, pos.entry_price);
        // No Market reduce-only close, no new entry.
        assert!(!orders.iter().any(|o| o.reduce_only && matches!(o.order_type, OrderTypeReq::Market)),
            "no Market reduce-only close while paused-not-flattened");
        assert!(orders.iter().all(|o| o.reduce_only), "no new (non-reduce_only) entry while paused");
    }

    #[test]
    fn trend_close_context_contains_entry_provenance() {
        let mut strategy = warmed_strategy(false);
        strategy.entry_attribution = Some(crate::strategy::trade_journal::RegimeAttribution {
            regime_at_entry: Some("trending".into()),
            regime_confidence: Some(0.9),
            regime_model_version: Some("rf-v1".into()),
            regime_artifact_sha256: Some("abc".into()),
            regime_feature_contract_hash: Some("features-v1".into()),
            ml_gate_decision: Some("allowed".into()),
            router_mode: Some("active".into()),
            router_action: Some("route".into()),
            router_engine: Some("trend".into()),
            router_size_mult: Some(1.0),
            decision_timestamp: Some(123),
            ml_age_ms: Some(25),
            ..Default::default()
        });
        let context = strategy.build_close_context(95.0, 110.0, Some(0.5), None);
        let value: serde_json::Value =
            serde_json::from_str(context.context_json.as_deref().unwrap()).unwrap();
        assert_eq!(value["regime_model_version"], "rf-v1");
        assert_eq!(value["regime_artifact_sha256"], "abc");
        assert_eq!(value["regime_feature_contract_hash"], "features-v1");
        assert_eq!(value["router_engine"], "trend");
        assert_eq!(value["ml_age_ms"], 25);
    }

    // ── 2026-11-27 XRP incident: one entry at a time ──

    fn entry_fill(cid: Option<&str>, side: OrderSide, price: f64, qty: f64) -> Fill {
        Fill {
            fill_id: "f".into(), order_id: "paper_1".into(),
            client_order_id: cid.map(|c| c.to_string()),
            symbol: "TESTPAIR-USDT".into(), side, price, quantity: qty, fee: 0.0,
            timestamp: 1_700_000_001_000,
        }
    }

    fn run_fill(s: &mut TrendStrategy, f: Fill) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(s.on_fill(&f)).unwrap();
    }

    fn entries(orders: &[OrderRequest]) -> Vec<&OrderRequest> {
        orders.iter().filter(|o| !o.reduce_only).collect()
    }

    #[test]
    fn only_one_entry_order_while_the_first_is_waiting_for_its_fill() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let mut placed = 0;
        // 144 ticks over ~5 s (the paper fill cooldown window) — the incident shape.
        for k in 0..144 {
            let mut ctx = tick_at(last);
            ctx.timestamp += k * 35;
            placed += entries(&run_tick(&mut s, ctx)).len();
        }
        assert_eq!(placed, 1, "exactly one entry may be outstanding; got {placed}");
        assert!(s.pending_entry.is_some());
        assert!(s.deployed_capital() > 0.0, "a resting entry must count toward deployed capital");
    }

    #[test]
    fn entry_order_carries_its_own_client_id() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let orders = run_tick(&mut s, tick_at(last));
        let cid = entries(&orders)[0].client_order_id.clone().expect("entry must be tagged");
        assert!(cid.starts_with("trend_TESTPAIR-USDT_entry_"), "got {cid}");
    }

    #[test]
    fn stale_entry_is_cancelled_after_timeout_then_a_new_one_may_be_placed() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let first = entries(&run_tick(&mut s, tick_at(last)))[0].client_order_id.clone().unwrap();
        let mut late = tick_at(last);
        late.timestamp += PENDING_ENTRY_TIMEOUT_MS + 1;
        assert!(entries(&run_tick(&mut s, late)).is_empty(), "the timeout tick only cancels");
        assert_eq!(s.pending_cancels(), vec![first.clone()]);
        assert!(s.pending_entry.is_none() && s.deployed_capital() == 0.0);
        let mut next = tick_at(last);
        next.timestamp += PENDING_ENTRY_TIMEOUT_MS + 100;
        let again = run_tick(&mut s, next);
        let second = entries(&again)[0].client_order_id.clone().unwrap();
        assert_ne!(first, second, "a fresh entry gets a fresh id");
    }

    #[test]
    fn exit_fill_never_opens_a_position_while_an_entry_waits() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let cid = entries(&run_tick(&mut s, tick_at(last)))[0].client_order_id.clone().unwrap();
        // A late reduce-only exit fill from the previous position (owner tag, no entry id).
        run_fill(&mut s, entry_fill(Some("owner:2#"), OrderSide::Sell, last, 10.0));
        assert!(s.position.is_none(), "exit fill must not be taken as the entry");
        assert!(s.pending_entry.is_some(), "the entry is still waiting");
        // The real entry fill opens the position.
        run_fill(&mut s, entry_fill(Some(&format!("owner:2#{cid}")), OrderSide::Buy, last, 5.0));
        let pos = s.position.as_ref().expect("entry fill opens the position");
        assert_eq!(pos.remaining_qty, 5.0);
        assert!(s.pending_entry.is_none() && s.pending_entry_notional == 0.0);
    }

    #[test]
    fn extra_entry_fill_is_merged_not_treated_as_an_exit() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let cid = entries(&run_tick(&mut s, tick_at(last)))[0].client_order_id.clone().unwrap();
        let tag = format!("owner:2#{cid}");
        run_fill(&mut s, entry_fill(Some(&tag), OrderSide::Buy, 100.0, 5.0));
        // Before the fix this second fill reduced the position to zero and
        // orphaned the inventory (the XRP incident).
        run_fill(&mut s, entry_fill(Some(&tag), OrderSide::Buy, 110.0, 5.0));
        let pos = s.position.as_ref().expect("position must survive");
        assert_eq!(pos.remaining_qty, 10.0);
        assert!((pos.entry_price - 105.0).abs() < 1e-9, "weighted average entry, got {}", pos.entry_price);
    }

    /// Regression (2026-11-28): with a fixed-size window (live 500, replay 200)
    /// the length-based new-bar check froze every trend indicator once full.
    #[test]
    fn trend_indicators_keep_updating_with_a_fixed_size_sliding_window() {
        let tg = crate::notifications::TelegramBot::new("", "");
        let mut s = test_trend("SLIDE-USDT", &base_test_config(), tg);
        s.position = None;
        let all: Vec<Bar> = (0..400).map(|i| {
            let c = 100.0 + i as f64 * 0.5;
            Bar::new(c, c + 0.4, c - 0.4, c, 100.0, 1_700_000_000_000 + i * 3_600_000)
        }).collect();
        let window = 60;
        let mut ema_after_first_window = 0.0;
        for i in window..=all.len() {
            let mut ctx = tick_at(all[i - 1].close);
            ctx.recent_bars = all[i - window..i].to_vec();
            ctx.replay = true;
            run_tick(&mut s, ctx);
            if i == window { ema_after_first_window = s.ema_slow.value(); }
        }
        assert_eq!(s.last_bar_ts, Some(all[399].timestamp));
        assert!(s.ema_slow.value() > ema_after_first_window + 50.0,
            "slow EMA must follow the rising price after the window is full: {} vs {}",
            s.ema_slow.value(), ema_after_first_window);
    }

    #[test]
    fn dropped_entry_clears_pending_and_allows_a_new_entry() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let cid = entries(&run_tick(&mut s, tick_at(last)))[0].client_order_id.clone().unwrap();
        s.on_order_dropped(&format!("owner:2#{cid}"));
        assert!(s.pending_entry.is_none() && s.deployed_capital() == 0.0);
        assert_eq!(entries(&run_tick(&mut s, tick_at(last))).len(), 1, "can enter again");
    }

    #[test]
    fn exits_are_booked_net_of_fees_and_corrected_on_fill() {
        let last = 100.0 * 1.005_f64.powi(259);
        let mut s = uptrend_strategy();
        let cid = entries(&run_tick(&mut s, tick_at(last)))[0].client_order_id.clone().unwrap();
        // entry fill: 10 units @ 100, fee 0.5 (5 bps)
        let mut f = entry_fill(Some(&format!("owner:2#{cid}")), OrderSide::Buy, 100.0, 10.0);
        f.fee = 0.5;
        run_fill(&mut s, f);
        let pos = s.position.as_ref().unwrap();
        assert!((pos.entry_fee_per_unit - 0.05).abs() < 1e-12 && (pos.fee_rate - 0.0005).abs() < 1e-12);
        // force a full exit at 110 (booked at decision time)
        s.realized_pnl = 0.0;
        s.force_flat();
        let mut ctx = tick_at(110.0);
        ctx.recent_bars = Vec::new();
        run_tick(&mut s, ctx);
        // gross 100 − entry fee 0.5 − est. exit fee 0.55
        assert!((s.realized_pnl - (100.0 - 0.5 - 0.55)).abs() < 1e-9, "booked {}", s.realized_pnl);
        // the exit actually fills at 109.9 with fee 0.6 → correct to the real fill
        let mut x = entry_fill(Some("owner:2#"), OrderSide::Sell, 109.9, 10.0);
        x.fee = 0.6;
        run_fill(&mut s, x);
        assert!((s.realized_pnl - (99.0 - 0.5 - 0.6)).abs() < 1e-9, "corrected {}", s.realized_pnl);
        assert!(s.pending_exits.is_empty());
    }
}
