use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub exchange: ExchangeConfig,
    pub pairs: PairList,
    pub grid: GridConfig,
    #[serde(default)]
    pub trend: TrendConfig,
    pub risk: RiskConfig,
    #[serde(default)]
    pub capital: CapitalConfig,
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub mean_reversion: MeanReversionConfig,
    pub ml: Option<MlConfig>,
    #[serde(default, alias = "signal_copy")]
    pub signal: Option<SignalConfig>,
    pub swing: Option<SwingConfig>,
    #[serde(default = "default_timeframe")]
    pub timeframe: String,
    #[serde(default)]
    pub paper: PaperConfig,
    #[serde(default)]
    pub price_integrity: PriceIntegrityConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
}

/// PPO routing is intentionally opt-in: only the explicit `live` mode may
/// affect active strategies. Shadow (and unknown) modes remain observational.
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingConfig {
    #[serde(default)]
    pub mode: String,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self { mode: "shadow".to_string() }
    }
}

impl RoutingConfig {
    pub fn is_live(&self) -> bool {
        self.mode.eq_ignore_ascii_case("live")
    }
}

fn default_timeframe() -> String { "1m".to_string() }

/// Paper-trading realism knobs: adverse slippage on taker fills and tiered
/// maker/taker fees. Defaults (0 / 10 / 10) reproduce the original flat-0.1%,
/// zero-slippage behavior so existing tests and back-compat configs are
/// unchanged until an operator opts in.
#[derive(Debug, Clone, Deserialize)]
pub struct PaperConfig {
    /// Adverse slippage (bps) on taker fills only. 0 = off (old behavior).
    #[serde(default)]
    pub slippage_bps: f64,
    #[serde(default = "default_10")]
    pub taker_fee_bps: f64,
    #[serde(default = "default_10")]
    pub maker_fee_bps: f64,
    /// Paper execution stays simulated; this only chooses Binance market-data source.
    /// Default false uses production market data for realistic paper fills/quotes.
    #[serde(default)]
    pub market_data_testnet: bool,
}

impl Default for PaperConfig {
    fn default() -> Self {
        Self { slippage_bps: 0.0, taker_fee_bps: 10.0, maker_fee_bps: 10.0, market_data_testnet: false }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PriceIntegrityConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_200")]
    pub stdev_window: u32,
    #[serde(default = "default_10")]
    pub stdev_k: f64,
    #[serde(default = "default_0_5")]
    pub min_deviation_pct: f64,
    #[serde(default = "default_1")]
    pub verify_tolerance_pct: f64,
    #[serde(default = "default_800")]
    pub verify_timeout_ms: u64,
    #[serde(default = "default_3u")]
    pub recover_consecutive_ticks: u32,
    #[serde(default = "default_true")]
    pub enable_gate_fallback: bool,
}

impl Default for PriceIntegrityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stdev_window: 200,
            stdev_k: 10.0,
            min_deviation_pct: 0.5,
            verify_tolerance_pct: 1.0,
            verify_timeout_ms: 800,
            recover_consecutive_ticks: 3,
            enable_gate_fallback: true,
        }
    }
}

impl PriceIntegrityConfig {
    /// Reject non-positive numeric knobs so a misconfig can't silently disable
    /// the filter. Mirrors TrendConfig::validate().
    pub fn validate(&self) -> Result<()> {
        if self.stdev_window == 0 {
            anyhow::bail!("price_integrity.stdev_window must be > 0");
        }
        if self.stdev_k <= 0.0 {
            anyhow::bail!("price_integrity.stdev_k must be > 0");
        }
        if self.min_deviation_pct <= 0.0 {
            anyhow::bail!("price_integrity.min_deviation_pct must be > 0");
        }
        if self.verify_tolerance_pct <= 0.0 {
            anyhow::bail!("price_integrity.verify_tolerance_pct must be > 0");
        }
        if self.verify_timeout_ms == 0 {
            anyhow::bail!("price_integrity.verify_timeout_ms must be > 0");
        }
        if self.recover_consecutive_ticks == 0 {
            anyhow::bail!("price_integrity.recover_consecutive_ticks must be > 0");
        }
        Ok(())
    }
}

fn default_200() -> u32 { 200 }
fn default_800() -> u64 { 800 }
fn default_3u() -> u32 { 3 }


/// Centralized capital accounting config (Phase A: visibility only).
#[derive(Debug, Deserialize)]
pub struct CapitalConfig {
    /// Minimum portfolio reserve kept in USDT, as a % of total equity.
    #[serde(default = "default_reserve_pct")]
    pub reserve_limit_pct: f64,
    /// Total paper-account USDT (seeds the paper-trading balance). Decoupled from
    /// any one strategy's budget so scaling the account doesn't also hand one
    /// strategy the whole pool. Default 10000 for back-compat.
    #[serde(default = "default_account_usdt")]
    pub account_usdt: f64,
    /// Max cumulative deployed capital per strategy name. Enforced by
    /// CapitalManager::request_capital so no single strategy (e.g. grid
    /// accumulating inventory) can monopolize the shared pool and starve the
    /// others. Strategies absent from the map are uncapped.
    #[serde(default)]
    pub budgets: std::collections::BTreeMap<String, f64>,
}

impl Default for CapitalConfig {
    fn default() -> Self {
        Self {
            reserve_limit_pct: 20.0,
            account_usdt: 10_000.0,
            budgets: std::collections::BTreeMap::new(),
        }
    }
}

fn default_reserve_pct() -> f64 { 20.0 }
fn default_account_usdt() -> f64 { 10_000.0 }

#[derive(Debug, Deserialize, Default)]
#[serde(from = "ExchangeRaw")]
pub struct ExchangeConfig {
    pub name: String,
    pub api_key_env: String,
    pub api_secret_env: String,
    pub testnet: bool,
}

/// Accept both string ("binance") and full struct formats
#[derive(Deserialize)]
#[serde(untagged)]
enum ExchangeRaw {
    Full { name: String, api_key_env: String, api_secret_env: String, testnet: bool },
    NameOnly(String),
}

impl Default for ExchangeRaw {
    fn default() -> Self { Self::NameOnly("binance".to_string()) }
}

impl From<ExchangeRaw> for ExchangeConfig {
    fn from(raw: ExchangeRaw) -> Self {
        match raw {
            ExchangeRaw::Full { name, api_key_env, api_secret_env, testnet } => Self {
                name, api_key_env, api_secret_env, testnet,
            },
            ExchangeRaw::NameOnly(name) => {
                let (api_key_env, api_secret_env) = if name.contains("gate") {
                    ("GATE_API_KEY".to_string(), "GATE_API_SECRET".to_string())
                } else {
                    ("BINANCE_API_KEY".to_string(), "BINANCE_API_SECRET".to_string())
                };
                Self {
                    name,
                    api_key_env,
                    api_secret_env,
                    testnet: false,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PairConfig {
    pub symbol: String,
    pub step_size: f64,
    pub tick_size: f64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool { true }

/// Parses YAML pairs list into a HashMap keyed by symbol
#[derive(Debug, Deserialize)]
#[serde(from = "Vec<PairConfig>")]
pub struct PairList(pub HashMap<String, PairConfig>);

impl From<Vec<PairConfig>> for PairList {
    fn from(list: Vec<PairConfig>) -> Self {
        let map = list.into_iter()
            .map(|p| (p.symbol.clone(), p))
            .collect();
        Self(map)
    }
}

impl std::ops::Deref for PairList {
    type Target = HashMap<String, PairConfig>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GridConfig {
    /// Run the grid at all. Default true. Off = no grid strategy is created
    /// (2026-11-30: the corrected replay showed the grid losing on every coin
    /// in the 2025-26 decline).
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub levels: u8,
    pub capital_usdt: f64,
    #[serde(default, alias = "min_usdt_reserve")]
    pub min_reserve: f64,
    #[serde(default = "default_1_5")]
    pub spacing_multiplier: f64,
    // Configurable grid gate thresholds (defaults match old hard-coded constants)
    #[serde(default = "default_22")]
    pub adx_range_max: f64,
    #[serde(default = "default_55")]
    pub chop_range_min: f64,
    #[serde(default = "default_005")]
    pub natr_floor: f64,
    #[serde(default = "default_04")]
    pub natr_ceil: f64,
    #[serde(default = "default_60")]
    pub fill_cooldown_secs: i64,
    /// Block grid when ML regime=Trending AND confidence >= this threshold.
    /// Default 0.75 (was hard-coded 0.55 which blocked everything).
    #[serde(default = "default_075")]
    pub ml_trending_block_threshold: f64,
    /// Block grid when ML regime=Danger AND confidence >= this threshold.
    #[serde(default = "default_055")]
    pub ml_danger_block_threshold: f64,
    /// Max inventory notional (qty × price) as a % of granted capital at which
    /// grid stops placing BUYS — sells still place to unwind. Bounds downtrend
    /// accumulation so grid can't build an oversized bag even within its budget.
    #[serde(default = "default_60_pct")]
    pub max_inventory_pct: f64,
}

fn default_1_5() -> f64 { 1.5 }
fn default_22() -> f64 { 22.0 }
fn default_55() -> f64 { 55.0 }
fn default_005() -> f64 { 0.005 }
fn default_04() -> f64 { 0.04 }
fn default_60() -> i64 { 60 }
fn default_60_pct() -> f64 { 60.0 }
fn default_075() -> f64 { 0.75 }
fn default_055() -> f64 { 0.55 }

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrendConfig {
    #[serde(default)]
    pub ema_fast: u32,
    #[serde(default)]
    pub ema_slow: u32,
    #[serde(default)]
    pub ema_trend: u32,
    #[serde(default)]
    pub rsi_period: u32,
    #[serde(default)]
    pub rsi_min: f64,
    #[serde(default)]
    pub rsi_max: f64,
    #[serde(default)]
    pub min_signal_score: u8,
    #[serde(default)]
    pub confirmation_ticks: u8,
    #[serde(default = "default_2", alias = "rr_ratio")]
    pub risk_reward_ratio: f64,
    #[serde(default = "default_10k")]
    pub capital: f64,
    #[serde(default = "default_2")]
    pub risk_per_trade_pct: f64,
    #[serde(default = "default_25")]
    pub max_position_pct: f64,
    #[serde(default = "default_2_5")]
    pub trailing_stop_atr_mult: f64,
    #[serde(default = "default_2_u8")]
    pub exit_signal_threshold: u8,
    #[serde(default = "default_0_2")]
    pub sl_buffer_pct: f64,
    #[serde(default = "default_25")]
    pub adx_gate_threshold: f64,
    #[serde(default = "default_20")]
    pub adx_exit_threshold: f64,
    #[serde(default = "default_38")]
    pub choppiness_threshold: f64,
    #[serde(default = "default_1_2")]
    pub volume_ratio_threshold: f64,
    #[serde(default = "default_4_u8")]
    pub entry_score_threshold: u8,
    #[serde(default = "default_65")]
    pub rsi_long_max: f64,
    #[serde(default = "default_35")]
    pub rsi_short_min: f64,
    /// Allow short trades. Default false (long-only). When true, Direction::Down generates sell entries.
    #[serde(default)]
    pub trade_shorts: bool,
    /// If set (e.g. "gateio_usdt_perp"), open SHORT positions are marked /
    /// triggered / exited against the perpetual mark instead of the spot mid.
    /// Longs always use spot. None disables (old behavior).
    #[serde(default)]
    pub perp_mark_source: Option<String>,
    /// Accrue funding on open shorts every 8h (requires perp_mark_source).
    #[serde(default)]
    pub funding_accrual: bool,
    /// ML regime gate: skip NEW entries when regime ∈ {Ranging, Danger} at
    /// confidence ≥ min_regime_confidence. Entries only — open positions keep
    /// being managed (TP/SL/trailing). Default false (back-compat).
    #[serde(default)]
    pub regime_gate: bool,
    /// Minimum classifier confidence to trust a Ranging/Danger label and gate
    /// the entry. Below this, fall back to TA (matches regime-pusher
    /// "low-conf → TA-gated" philosophy). Default 0.55.
    #[serde(default = "default_055")]
    pub min_regime_confidence: f64,
    /// Pairs the trend engine is allowed to trade. Empty = all configured
    /// pairs (back-compat). Used to exclude coins where trend has no edge
    /// (e.g. ETH lost −$1,243 all-time while BNB made +$569 — trend is
    /// coin-specific, not regime-fixable). Mirrors swing's enabled_pairs.
    #[serde(default)]
    pub enabled_pairs: Vec<String>,
    /// Maximum concurrent trend positions across ALL pairs, counting an entry
    /// order still waiting to fill. 0 = unlimited (back-compat). This key sat
    /// in strategy.yaml for months with no reader (thesis §5.4.1 item 4).
    #[serde(default)]
    pub max_positions: usize,
    /// `trend.enabled: false` builds no trend instances (open positions are
    /// left on disk untouched). Option so a missing key, or a missing trend
    /// block (derived Default), still means ON — see `is_enabled`.
    #[serde(default)]
    pub enabled: Option<bool>,
}

fn default_10k() -> f64 { 10000.0 }
fn default_25() -> f64 { 25.0 }
fn default_2_u8() -> u8 { 2 }
fn default_0_2() -> f64 { 0.2 }
fn default_2_5() -> f64 { 2.5 }
fn default_38() -> f64 { 38.0 }
fn default_1_2() -> f64 { 1.2 }
fn default_4_u8() -> u8 { 4 }
fn default_65() -> f64 { 65.0 }
fn default_35() -> f64 { 35.0 }
fn default_20() -> f64 { 20.0 }

#[derive(Debug, Deserialize)]
pub struct RiskConfig {
    pub max_drawdown_pct: f64,
    pub daily_loss_limit_pct: f64,
    #[serde(default, alias = "max_base_exposure_pct")]
    pub max_exposure_pct: f64,
}

#[derive(Debug, Deserialize)]
pub struct TelegramConfig {
    #[serde(default = "default_telegram_token_env")]
    pub token_env: String,
    #[serde(default = "default_telegram_chat_id_env")]
    pub chat_id_env: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            token_env: default_telegram_token_env(),
            chat_id_env: default_telegram_chat_id_env(),
            enabled: true,
        }
    }
}

fn default_telegram_token_env() -> String { "TELEGRAM_BOT_TOKEN".to_string() }
fn default_telegram_chat_id_env() -> String { "TELEGRAM_CHAT_ID".to_string() }

#[derive(Debug, Deserialize)]
pub struct MlConfig {
    pub model_path: String,
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct SignalConfig {
    pub enabled: bool,
    /// Whether THIS engine's SL/TP manage loop runs. The Python listener is the
    /// sole position manager and sole exchange executor for signal positions;
    /// when this mirror also managed the shared signal_positions.json, its
    /// stale-snapshot closes raced Python's (duplicate CLOSE rows in
    /// signal_journal.db + ghost exit prices in trades.db — 2026-09/10 audit).
    /// false = read-only mirror (status / Telegram / journal enrichment).
    #[serde(default = "default_true")]
    pub manage_positions: bool,
    #[serde(default)]
    pub audit_mode: bool,
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    #[serde(default = "default_max_positions")]
    pub max_positions: u8,
    #[serde(default = "default_3")]
    pub per_trade_risk_pct: f64,
    #[serde(default = "default_10")]
    pub capital_pct: f64,
    #[serde(default = "default_1000")]
    pub max_capital_usdt: f64,
    #[serde(default)]
    pub min_rr_ratio: f64,
    #[serde(default = "default_10")]
    pub max_sl_distance_pct: f64,
    #[serde(default = "default_2")]
    pub default_sl_atr_multiplier: f64,
    #[serde(default = "default_3")]
    pub max_entry_zone_pct: f64,
    #[serde(default = "default_5")]
    pub min_quality_score: u8,
    #[serde(default = "default_33")]
    pub tp1_close_pct: f64,
    #[serde(default = "default_50")]
    pub tp2_close_pct: f64,
    #[serde(default = "default_5_f64")]
    pub daily_loss_limit_pct: f64,
    #[serde(default = "default_10_u32")]
    pub max_trades_per_day: u32,
    #[serde(default = "default_5_u64")]
    pub cooldown_minutes: u64,
    #[serde(default)]
    pub use_btc_correlation_gate: bool,
    #[serde(default)]
    pub blacklisted_pairs: Vec<String>,
    #[serde(default = "default_session_name")]
    pub session_name: String,
}

fn default_ai_model() -> String { "deepseek-chat".to_string() }
fn default_max_positions() -> u8 { 3 }
fn default_3() -> f64 { 3.0 }
fn default_3_usize() -> usize { 3 }
fn default_10() -> f64 { 10.0 }
fn default_1000() -> f64 { 1000.0 }
fn default_2() -> f64 { 2.0 }
fn default_5() -> u8 { 5 }
fn default_5_f64() -> f64 { 5.0 }
fn default_33() -> f64 { 33.0 }
fn default_50() -> f64 { 50.0 }
fn default_10_u32() -> u32 { 10 }
fn default_5_u64() -> u64 { 5 }
fn default_session_name() -> String { "signal_listener".to_string() }

impl AppConfig {
    pub fn load(path: &str) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let config: AppConfig = serde_yaml::from_str(&content)?;
        config.trend.validate()?;
        config.price_integrity.validate()?;
        Ok(config)
    }
}

impl TrendConfig {
    /// Trend runs unless the yaml says `enabled: false`.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Step 1 hardening: the Chandelier multiplier must be > 0. A zero/negative
    /// value would otherwise silently fall back to the hardcoded 2.0 in
    /// trend.rs and mislead the operator. Called from AppConfig::load so boot,
    /// validate_config (CI), and backtest_replay all enforce it.
    pub fn validate(&self) -> Result<()> {
        if self.trailing_stop_atr_mult <= 0.0 {
            anyhow::bail!(
                "trend.trailing_stop_atr_mult must be > 0 (got {})",
                self.trailing_stop_atr_mult
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MeanReversionConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Per-entry notional base (USDT) MR requests from the shared capital pool.
    /// Replaces the old hardcoded 100.0 that left MR sizing ~0 whenever the pool
    /// was low. Bounded cumulatively by `capital.budgets.mean_reversion`.
    #[serde(default = "default_mr_capital")]
    pub capital: f64,
    /// Flush trigger: enter when price drops more than this fraction in the 30s window.
    #[serde(default = "default_drop_thr")]
    pub drop_thr: f64,
    /// Take-profit fraction above entry (default 2% — the high-win config from the backtest).
    #[serde(default = "default_tp_pct")]
    pub tp_pct: f64,
    /// Stop-loss fraction below entry (default 3%).
    #[serde(default = "default_stop_pct")]
    pub stop_pct: f64,
    /// If true, skip entries during Trending regime (default false — the backtest showed
    /// the regime filter blocked 97% of flushes; relaxed gates give a real edge at 2%).
    #[serde(default)]
    pub regime_gate: bool,
    #[serde(default)]
    pub classifier: ClassifierCfg,
}

impl Default for MeanReversionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            capital: default_mr_capital(),
            drop_thr: default_drop_thr(),
            tp_pct: default_tp_pct(),
            stop_pct: default_stop_pct(),
            regime_gate: false,
            classifier: ClassifierCfg::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClassifierCfg {
    #[serde(default = "default_w_retrace")]
    pub w_retrace: f64,
    #[serde(default = "default_w_refill")]
    pub w_refill: f64,
    #[serde(default = "default_w_exhaust")]
    pub w_exhaust: f64,
    #[serde(default = "default_w_liq")]
    pub w_liq: f64,
    #[serde(default = "default_w_corr")]
    pub w_corr: f64,
    #[serde(default = "default_enter_threshold")]
    pub enter_threshold: f64,
    #[serde(default = "default_full_size_margin")]
    pub full_size_margin: f64,
}

impl Default for ClassifierCfg {
    fn default() -> Self {
        Self {
            w_retrace: default_w_retrace(),
            w_refill: default_w_refill(),
            w_exhaust: default_w_exhaust(),
            w_liq: default_w_liq(),
            w_corr: default_w_corr(),
            enter_threshold: default_enter_threshold(),
            full_size_margin: default_full_size_margin(),
        }
    }
}

fn default_w_retrace() -> f64 { 1.0 }
fn default_w_refill() -> f64 { 1.0 }
fn default_w_exhaust() -> f64 { 1.0 }
fn default_w_liq() -> f64 { 0.5 }
fn default_w_corr() -> f64 { 1.5 }
fn default_enter_threshold() -> f64 { 0.0 }
fn default_full_size_margin() -> f64 { 1.5 }
fn default_drop_thr() -> f64 { 0.02 }
fn default_tp_pct() -> f64 { 0.02 }
fn default_mr_capital() -> f64 { 100.0 }
fn default_stop_pct() -> f64 { 0.03 }

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RunnerExitMode {
    OppositeBand,
    ChandelierOnly,
    BandOrChandelier,
}

impl Default for RunnerExitMode {
    fn default() -> Self { Self::BandOrChandelier }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SwingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_runner_exit")]
    pub runner_exit: RunnerExitMode,
    #[serde(default = "default_htf")]
    pub htf_period: String,
    #[serde(default = "default_ltf")]
    pub ltf_period: String,
    #[serde(default = "default_20_usize")]
    pub donchian_period: usize,
    #[serde(default = "default_0_5")]
    pub band_atr_mult: f64,
    #[serde(default = "default_14_usize")]
    pub rsi_period: usize,
    #[serde(default = "default_30")]
    pub rsi_oversold: f64,
    #[serde(default = "default_1_5")]
    pub volume_multiplier: f64,
    #[serde(default = "default_20_usize")]
    pub volume_avg_period: usize,
    #[serde(default = "default_14_usize")]
    pub atr_period: usize,
    #[serde(default = "default_1_5")]
    pub atr_stop_mult: f64,
    #[serde(default = "default_2")]
    pub min_rr: f64,
    /// Min confirmation score (of 5) required for entry. Default 3 (backtested);
    /// lower = braver (more entries at the cost of weaker setups).
    #[serde(default = "default_3_usize")]
    pub min_score: usize,
    #[serde(default = "default_1")]
    pub risk_per_trade_pct: f64,
    #[serde(default = "default_22")]
    pub adx_range_entry: f64,
    #[serde(default = "default_28")]
    pub adx_trend_exit: f64,
    #[serde(default = "default_10k")]
    pub capital: f64,
    #[serde(default = "default_48_usize")]
    pub max_bars_in_trade: usize,
    /// Restrict the swing strategy to these pairs (dash-free or dashed, e.g.
    /// "ETH-USDT" / "ETHUSDT"). Empty = run on every enabled pair. The backtest
    /// showed edge concentrated on ETH (DOGE loses, XRP inconclusive), so
    /// production should set this explicitly.
    #[serde(default)]
    pub enabled_pairs: Vec<String>,
    /// Exchange LOT_SIZE step + PRICE_FILTER tick, set per-symbol at wiring time
    /// (main.rs reads them from PairConfig). Used to round resting-order qty/price
    /// so live orders don't get rejected for filter mismatches. None on test/backtest.
    #[serde(default)]
    pub step_size: Option<f64>,
    #[serde(default)]
    pub tick_size: Option<f64>,
    /// Entry mode: false (default) = Market entry (today's behavior, sweep "Mode
    /// A"); true = rest a LIMIT_MAKER buy at the decision price and cancel if
    /// unfilled after `entry_timeout_bars` (sweep "Mode B"). The retuned sweep's
    /// only positive OOS cell (+$204, ETH 2.5/B) was maker-entry; live Market
    /// entry is only ~breakeven OOS. Paper-validatable now; live resting orders
    /// need the user-data-stream (not yet wired).
    #[serde(default)]
    pub maker_entry: bool,
    /// LTF bars a resting maker entry may sit unfilled before being cancelled.
    #[serde(default = "default_entry_timeout_bars")]
    pub entry_timeout_bars: i64,
}

fn default_entry_timeout_bars() -> i64 { 2 }

fn default_runner_exit() -> RunnerExitMode { RunnerExitMode::BandOrChandelier }
fn default_htf() -> String { "1h".to_string() }
fn default_ltf() -> String { "5m".to_string() }
fn default_20_usize() -> usize { 20 }
fn default_14_usize() -> usize { 14 }
fn default_0_5() -> f64 { 0.5 }
fn default_30() -> f64 { 30.0 }
fn default_1() -> f64 { 1.0 }
fn default_28() -> f64 { 28.0 }
fn default_48_usize() -> usize { 48 }

#[cfg(test)]
mod paper_config_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Wrap {
        #[serde(default)]
        paper: PaperConfig,
    }

    #[test]
    fn paper_market_data_testnet_defaults_false() {
        let w: Wrap = serde_yaml::from_str("{}").unwrap();
        assert!(!w.paper.market_data_testnet);
    }

    #[test]
    fn paper_market_data_testnet_reads_true_when_set() {
        let w: Wrap = serde_yaml::from_str("paper:\n  market_data_testnet: true\n").unwrap();
        assert!(w.paper.market_data_testnet);
    }
}

#[cfg(test)]
mod regime_gate_config_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Wrap {
        trend: TrendConfig,
    }

    #[test]
    fn trend_regime_gate_defaults_false_when_absent() {
        let yaml = "trend:\n  ema_fast: 20\n";
        let w: Wrap = serde_yaml::from_str(yaml).unwrap();
        assert!(!w.trend.regime_gate, "regime_gate must default false");
        assert!(
            (w.trend.min_regime_confidence - 0.55).abs() < 1e-9,
            "min_regime_confidence must default 0.55, got {}",
            w.trend.min_regime_confidence
        );
    }

    #[test]
    fn trend_regime_gate_reads_true_when_set() {
        let yaml = "trend:\n  ema_fast: 20\n  regime_gate: true\n  min_regime_confidence: 0.7\n";
        let w: Wrap = serde_yaml::from_str(yaml).unwrap();
        assert!(w.trend.regime_gate);
        assert!((w.trend.min_regime_confidence - 0.7).abs() < 1e-9);
    }

    #[test]
    fn trend_enabled_pairs_defaults_empty_and_reads_list() {
        let yaml_absent = "trend:\n  ema_fast: 20\n";
        let w: Wrap = serde_yaml::from_str(yaml_absent).unwrap();
        assert!(w.trend.enabled_pairs.is_empty(), "enabled_pairs must default empty (= all pairs)");

        let yaml_set = "trend:\n  ema_fast: 20\n  enabled_pairs: [\"BNB-USDT\", \"DOGE-USDT\"]\n";
        let w: Wrap = serde_yaml::from_str(yaml_set).unwrap();
        assert_eq!(w.trend.enabled_pairs, vec!["BNB-USDT".to_string(), "DOGE-USDT".to_string()]);
    }
}

#[cfg(test)]
mod trailing_stop_config_tests {
    use super::*;

    #[test]
    fn trend_trailing_stop_atr_mult_must_be_positive() {
        // Zero and negative must be rejected (would otherwise silently hit the
        // 2.0 fallback in trend.rs and mislead the operator).
        let bad_zero = TrendConfig { trailing_stop_atr_mult: 0.0, ..Default::default() };
        assert!(bad_zero.validate().is_err(), "0.0 must be rejected");

        let bad_neg = TrendConfig { trailing_stop_atr_mult: -1.0, ..Default::default() };
        assert!(bad_neg.validate().is_err(), "negative must be rejected");

        let good = TrendConfig { trailing_stop_atr_mult: 2.0, ..Default::default() };
        assert!(good.validate().is_ok(), "2.0 must be accepted");
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_integrity_defaults_are_sane_and_valid() {
        let c = PriceIntegrityConfig::default();
        assert!(c.enabled, "default enabled = true");
        assert!(c.validate().is_ok(), "defaults must validate");
        assert_eq!(c.stdev_k, 10.0);
        assert_eq!(c.verify_tolerance_pct, 1.0);
        assert_eq!(c.verify_timeout_ms, 800);
        assert_eq!(c.recover_consecutive_ticks, 3);
    }

    #[test]
    fn price_integrity_rejects_nonpositive_numeric_knobs() {
        let mk = |k: f64| PriceIntegrityConfig { stdev_k: k, ..Default::default() };
        assert!(mk(0.0).validate().is_err(), "stdev_k=0 rejected");
        assert!(mk(-1.0).validate().is_err(), "stdev_k<0 rejected");
        let bad_tol = PriceIntegrityConfig { verify_tolerance_pct: 0.0, ..Default::default() };
        assert!(bad_tol.validate().is_err(), "tolerance=0 rejected");
        let bad_to = PriceIntegrityConfig { verify_timeout_ms: 0, ..Default::default() };
        assert!(bad_to.validate().is_err(), "timeout=0 rejected");
        let bad_win = PriceIntegrityConfig { stdev_window: 0, ..Default::default() };
        assert!(bad_win.validate().is_err(), "window=0 rejected");
        let bad_rec = PriceIntegrityConfig { recover_consecutive_ticks: 0, ..Default::default() };
        assert!(bad_rec.validate().is_err(), "recover=0 rejected");
    }

    #[test]
    fn price_integrity_loads_from_yaml_block() {
        let yaml = "pairs: []\nexchange: binance\ngrid: { levels: 1, capital_usdt: 1000 }\nrisk: { max_drawdown_pct: 10.0, daily_loss_limit_pct: 5.0, max_exposure_pct: 100.0 }\nprice_integrity:\n  enabled: true\n  stdev_k: 7.5\n";
        let cfg: AppConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.price_integrity.stdev_k, 7.5);
    }

    #[test]
    fn trend_enabled_defaults_on_and_can_be_switched_off() {
        assert!(TrendConfig::default().is_enabled(), "missing trend block → on");
        let on: TrendConfig = serde_yaml::from_str("ema_fast: 30").unwrap();
        assert!(on.is_enabled(), "missing key → on");
        let off: TrendConfig = serde_yaml::from_str("enabled: false").unwrap();
        assert!(!off.is_enabled());
    }
}