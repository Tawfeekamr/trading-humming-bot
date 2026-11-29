use serde::{Serialize, Deserialize};
use crate::models::order::OrderSide;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderTypeReq,
    pub price: Option<f64>,
    pub quantity: f64,
    pub time_in_force: Option<TimeInForceReq>,
    pub client_order_id: Option<String>,
    /// True for orders that only reduce existing exposure (exits). These bypass
    /// the circuit breaker so a halt can't trap open positions.
    #[serde(default)]
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum OrderTypeReq {
    Market,
    Limit,
    /// Post-only limit order (Binance `LIMIT_MAKER` / Gate.io `poc`). Rejected
    /// by the exchange if it would cross the book and execute as taker — so it
    /// never pays taker fees, at the cost of possibly not filling. `price` is
    /// the resting limit price and must be set.
    LimitMaker,
    /// Stop-market order (Binance `STOP_MARKET`): rests until `stop_price` is
    /// crossed, then fills at market. Used for protective/trailing exits —
    /// guarantees *execution*, not price (slippage on trigger). `price` is None.
    StopMarket { stop_price: f64 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum TimeInForceReq {
    Gtc,
    Ioc,
    Fok,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderResponse {
    // Binance sends orderId as a NUMBER and price/origQty as STRINGS; strict
    // String/f64 decoding failed every live order AFTER it was placed.
    #[serde(rename = "orderId", deserialize_with = "de_string_or_number")]
    pub order_id: String,
    #[serde(rename = "clientOrderId")]
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: OrderSide,
    #[serde(deserialize_with = "de_f64_flexible")]
    pub price: f64,
    #[serde(rename = "origQty", deserialize_with = "de_f64_flexible")]
    pub quantity: f64,
    pub status: OrderStatus,
}

/// Accept a JSON string or number as a String.
pub fn de_string_or_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!("expected string or number, got {other}"))),
    }
}

/// Accept a JSON number or numeric string as f64.
pub fn de_f64_flexible<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Number(n) => n.as_f64().ok_or_else(|| serde::de::Error::custom("bad number")),
        serde_json::Value::String(s) => s.parse::<f64>().map_err(serde::de::Error::custom),
        other => Err(serde::de::Error::custom(format!("expected number, got {other}"))),
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum OrderStatus {
    #[serde(rename = "NEW")]
    New,
    #[serde(rename = "PARTIALLY_FILLED")]
    PartiallyFilled,
    #[serde(rename = "FILLED")]
    Filled,
    #[serde(rename = "CANCELED")]
    Canceled,
    #[serde(rename = "REJECTED")]
    Rejected,
    #[serde(rename = "EXPIRED")]
    Expired,
    /// Any other venue status (e.g. PENDING_CANCEL, EXPIRED_IN_MATCH).
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelResult {
    #[serde(rename = "orderId")]
    pub order_id: String,
    pub symbol: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenOrder {
    #[serde(rename = "orderId")]
    pub order_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub price: f64,
    #[serde(rename = "origQty")]
    pub quantity: f64,
    #[serde(rename = "executedQty")]
    pub filled_quantity: f64,
    pub status: OrderStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fill {
    pub fill_id: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: OrderSide,
    pub price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBook {
    pub symbol: String,
    pub bids: Vec<(f64, f64)>,  // (price, quantity)
    pub asks: Vec<(f64, f64)>,
    pub timestamp: i64,
}

impl OrderBook {
    pub fn best_bid(&self) -> Option<f64> {
        self.bids.first().map(|(p, _)| *p)
    }

    pub fn best_ask(&self) -> Option<f64> {
        self.asks.first().map(|(p, _)| *p)
    }

    pub fn mid_price(&self) -> Option<f64> {
        match (self.best_bid(), self.best_ask()) {
            (Some(bid), Some(ask)) => Some((bid + ask) / 2.0),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Balance {
    pub asset: String,
    pub free: f64,
    pub locked: f64,
}
