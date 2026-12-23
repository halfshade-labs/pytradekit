#![forbid(unsafe_code)]

//! Validation of cash-wallet inputs from the account valuation snapshot.

use std::{collections::BTreeSet, fmt};

use dec as decimal;
use decimal::{Context, Decimal};
use serde::Deserialize;
use serde_json::Value;

const SCHEMA: u64 = 1;
const SCOPE: &str = "bn-okx-wallets-v1";
const NUMERAIRE: &str = "USDT";
const MAX_CAPTURE_MS: u64 = 900_000;
const MAX_SNAPSHOT_AGE_MS: u64 = 10_800_000;
const MAX_QUOTE_AGE_MS: u64 = 600_000;
const CLOCK_SKEW_MS: u64 = 5_000;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Venue {
    Bn,
    Okx,
}

impl Venue {
    fn code(self) -> &'static str {
        match self {
            Self::Bn => "BN",
            Self::Okx => "OKX",
        }
    }

    fn wallets(self) -> &'static [&'static str] {
        match self {
            Self::Bn => &["spot", "funding", "usd_m"],
            Self::Okx => &["trading", "funding"],
        }
    }
}

struct SpotInstrument<'a> {
    base: &'a str,
    venue: Venue,
}

impl fmt::Display for SpotInstrument<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}-{NUMERAIRE}_{}.SPOT", self.base, self.venue.code())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CashSnapshot {
    pub exchange: Venue,
    pub account_id: String,
    pub now_ms: u64,
    pub snapshot: Value,
}

#[derive(Debug, PartialEq)]
pub struct CashRow {
    pub asset: String,
    pub quantity: Decimal<128>,
    pub price: Decimal<128>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidSnapshot {
    Scope,
    CaptureTime,
    Wallets,
    Row,
    Quote,
    Quantity,
}

impl InvalidSnapshot {
    pub fn message(self) -> &'static str {
        match self {
            Self::Scope => "incomplete account valuation scope",
            Self::CaptureTime => "stale or skewed account capture",
            Self::Wallets => "incomplete account wallets",
            Self::Row => "invalid wallet row scope",
            Self::Quote => "missing or stale wallet quote",
            Self::Quantity => "invalid wallet quantity",
        }
    }
}

fn timestamp_ms(value: &Value) -> Option<u64> {
    if let Some(value) = value.as_u64() {
        return (1_000_000_000_000..10_000_000_000_000)
            .contains(&value)
            .then_some(value);
    }
    let text = value.as_str()?;
    if text.len() != 13 || !text.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn amount(value: &Value) -> Option<Decimal<128>> {
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    let mut context = Context::<Decimal<128>>::default();
    let number = context.parse(text.as_str()).ok()?;
    (number.is_finite() && !context.status().inexact()).then_some(number)
}

/// Validate a fresh, explicitly identified public reference for an unleveraged
/// Binance spot residual. The upper book price must put the whole row below
/// 0.1 USDT. This quote is evidence for reporting, never execution authority.
pub fn dust_reference_price(row: &Value, quote: &Value, now_ms: u64) -> Option<Decimal<128>> {
    let asset = row["asset"].as_str()?;
    if row["exchange"] != "BN"
        || row["wallet"] != "spot"
        || !matches!(asset, "MOVR" | "HEI")
        || quote["kind"] != "dust_reference"
        || quote["exchange"] != "KC"
        || quote["asset"] != asset
        || quote["inst_code"] != format!("{asset}-USDT_KC.SPOT")
    {
        return None;
    }
    let event = timestamp_ms(&quote["exchange_ms"])?;
    let receive = timestamp_ms(&quote["received_ms"])?;
    if event.saturating_sub(receive) > CLOCK_SKEW_MS
        || [event, receive].iter().any(|&stamp| {
            stamp.saturating_sub(now_ms) > CLOCK_SKEW_MS
                || now_ms.saturating_sub(stamp) > MAX_QUOTE_AGE_MS
        })
    {
        return None;
    }
    let price = amount(&quote["price"])?;
    let upper = amount(&quote["upper_price"])?;
    let quantity = amount(&row["quantity"])?;
    if price <= Decimal::zero() || upper < price
        || quantity <= Decimal::zero() || amount(&row["equity"])? != quantity
        || !amount(&row["liabilities"])?.is_zero()
        || !amount(&row["unrealized_pnl"])?.is_zero()
    {
        return None;
    }
    let mut math = Context::<Decimal<128>>::default();
    let limit = math.parse("0.1").ok()?;
    let mut upper_value = quantity;
    math.mul(&mut upper_value, &upper);
    (!math.status().inexact() && upper_value < limit).then_some(price)
}

fn matches_scope(row: &Value, source: &CashSnapshot) -> bool {
    row["exchange"].as_str() == Some(source.exchange.code())
        && row["account_id"].as_str() == Some(source.account_id.as_str())
}

fn verify_header(source: &CashSnapshot) -> Result<(), InvalidSnapshot> {
    let snapshot = &source.snapshot;
    let wallets = source.exchange.wallets();
    if snapshot["schema_version"].as_u64() != Some(SCHEMA)
        || snapshot["scope_version"].as_str() != Some(SCOPE)
        || snapshot["status"].as_str() != Some("complete")
        || !matches_scope(snapshot, source)
        || !snapshot["wallets"].as_array().is_some_and(|rows| {
            rows.iter()
                .map(Value::as_str)
                .eq(wallets.iter().map(|name| Some(*name)))
        })
    {
        return Err(InvalidSnapshot::Scope);
    }
    let capture = &snapshot["capture_end_ms"];
    let start = timestamp_ms(&snapshot["capture_start_ms"]).ok_or(InvalidSnapshot::CaptureTime)?;
    let end = timestamp_ms(capture).ok_or(InvalidSnapshot::CaptureTime)?;
    if !end
        .checked_sub(start)
        .is_some_and(|span| span <= MAX_CAPTURE_MS)
        || !source
            .now_ms
            .checked_sub(end)
            .is_some_and(|age| age <= MAX_SNAPSHOT_AGE_MS)
    {
        return Err(InvalidSnapshot::CaptureTime);
    }
    if !snapshot["sources"].as_array().is_some_and(|rows| {
        rows.iter()
            .map(|row| row["wallet"].as_str())
            .eq(wallets.iter().map(|name| Some(*name)))
            && rows
                .iter()
                .all(|row| row["status"].as_str() == Some("complete"))
    }) {
        return Err(InvalidSnapshot::Wallets);
    }
    Ok(())
}

fn verify_quote(
    quote: &Value,
    asset: &str,
    source: &CashSnapshot,
) -> Result<Decimal<128>, InvalidSnapshot> {
    if asset == NUMERAIRE {
        return Ok(Decimal::from(1u8));
    }
    let venue = match quote["exchange"].as_str() {
        Some("BN") => Venue::Bn,
        Some("OKX") if source.exchange == Venue::Okx => Venue::Okx,
        _ => return Err(InvalidSnapshot::Quote),
    };
    let instrument = SpotInstrument { base: asset, venue }.to_string();
    if quote["asset"].as_str() != Some(asset) || quote["inst_code"].as_str() != Some(&instrument) {
        return Err(InvalidSnapshot::Quote);
    }
    let event = timestamp_ms(&quote["exchange_ms"]).ok_or(InvalidSnapshot::Quote)?;
    let receive = timestamp_ms(&quote["received_ms"]).ok_or(InvalidSnapshot::Quote)?;
    if event.saturating_sub(receive) > CLOCK_SKEW_MS
        || [event, receive].iter().any(|&stamp| {
            stamp.saturating_sub(source.now_ms) > CLOCK_SKEW_MS
                || source.now_ms.saturating_sub(stamp) > MAX_QUOTE_AGE_MS
        })
    {
        return Err(InvalidSnapshot::Quote);
    }
    let price = amount(&quote["price"]).ok_or(InvalidSnapshot::Quote)?;
    if price <= Decimal::zero() {
        return Err(InvalidSnapshot::Quote);
    }
    Ok(price)
}

/// Return all validated cash rows in snapshot order.
///
/// Callers should also apply their asset-code validator before constructing the
/// input to preserve the account valuation producer's Unicode naming policy.
pub fn validate_cash_rows(source: &CashSnapshot) -> Result<Vec<CashRow>, InvalidSnapshot> {
    verify_header(source)?;
    let rows = source.snapshot["rows"]
        .as_array()
        .ok_or(InvalidSnapshot::Row)?;
    let mut seen = BTreeSet::new();
    let mut cash = Vec::new();
    for row in rows {
        let wallet = row["wallet"].as_str().ok_or(InvalidSnapshot::Row)?;
        let asset = row["asset"]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or(InvalidSnapshot::Row)?;
        if !source.exchange.wallets().contains(&wallet)
            || !matches_scope(row, source)
            || !seen.insert((wallet, asset))
        {
            return Err(InvalidSnapshot::Row);
        }
        let price = if row["quote"]["kind"] == "dust_reference" {
            dust_reference_price(row, &row["quote"], source.now_ms).ok_or(InvalidSnapshot::Quote)?
        } else {
            verify_quote(&row["quote"], asset, source)?
        };
        if wallet != "usd_m" {
            let quantity = amount(&row["quantity"]).ok_or(InvalidSnapshot::Quantity)?;
            cash.push(CashRow {
                asset: asset.into(),
                quantity,
                price,
            });
        }
    }
    Ok(cash)
}
