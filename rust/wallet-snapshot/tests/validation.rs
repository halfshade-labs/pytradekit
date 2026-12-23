use ptk_wallet_snapshot::{validate_cash_rows, CashSnapshot, InvalidSnapshot, Venue};
use serde_json::{json, Value};

const NOW: u64 = 1_790_000_000_000;

fn quote(venue: &str, instrument: &str) -> Value {
    json!({"asset": "BTC", "inst_code": instrument, "price": "100.00",
           "exchange": venue, "exchange_ms": NOW, "received_ms": NOW})
}

fn binance() -> CashSnapshot {
    let quoted = quote("BN", "BTC-USDT_BN.SPOT");
    CashSnapshot {
        exchange: Venue::Bn,
        account_id: "test".into(),
        now_ms: NOW,
        snapshot: json!({
            "schema_version": 1, "scope_version": "bn-okx-wallets-v1", "exchange": "BN",
            "account_id": "test", "wallets": ["spot", "funding", "usd_m"],
            "capture_start_ms": (NOW - 1).to_string(), "capture_end_ms": NOW, "status": "complete",
            "sources": [
                {"wallet": "spot", "status": "complete"},
                {"wallet": "funding", "status": "complete"},
                {"wallet": "usd_m", "status": "complete"}
            ],
            "rows": [
                {"wallet": "spot", "asset": "BTC", "account_id": "test", "exchange": "BN",
                 "quantity": "2.000000000000001", "quote": quoted},
                {"wallet": "funding", "asset": "BTC", "account_id": "test", "exchange": "BN",
                 "quantity": "-0.1", "quote": quoted},
                {"wallet": "usd_m", "asset": "BTC", "account_id": "test", "exchange": "BN",
                 "quantity": "7", "quote": quoted}
            ],
        }),
    }
}

#[test]
fn returns_ordered_exact_cash_amounts_and_excludes_derivatives() {
    let rows = validate_cash_rows(&binance()).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].asset, "BTC");
    assert_eq!(rows[0].quantity.to_string(), "2.000000000000001");
    assert_eq!(rows[0].price.to_string(), "100.00");
    assert_eq!(rows[1].quantity.to_string(), "-0.1");
}

#[test]
fn rejects_partial_foreign_duplicate_and_stale_snapshots() {
    let mut source = binance();
    source.snapshot["status"] = json!("partial");
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Scope));
    source.snapshot["status"] = json!("complete");
    source.snapshot["account_id"] = json!("foreign");
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Scope));
    source.snapshot["account_id"] = json!("test");
    source.snapshot["sources"][0]["status"] = json!("unavailable");
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Wallets));
    source.snapshot["sources"][0]["status"] = json!("complete");
    source.now_ms = NOW + 10_800_001;
    assert_eq!(
        validate_cash_rows(&source),
        Err(InvalidSnapshot::CaptureTime)
    );
    source.now_ms = NOW;
    source.snapshot["rows"][1]["wallet"] = json!("spot");
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Row));
}

#[test]
fn rejects_missing_expired_and_wrong_instrument_quotes_even_for_derivatives() {
    let mut source = binance();
    source.snapshot["rows"][2]["quote"]["inst_code"] = json!("ETH-USDT_BN.SPOT");
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Quote));
    source.snapshot["rows"][2]["quote"] = quote("BN", "BTC-USDT_BN.SPOT");
    source.snapshot["rows"][1]["quote"]["exchange_ms"] = json!(NOW - 600_001);
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Quote));
    source.snapshot["rows"][1]["quote"]["exchange_ms"] = json!(NOW - 600_000);
    assert!(validate_cash_rows(&source).is_ok());
    source.snapshot["rows"][1]["quote"] = Value::Null;
    assert_eq!(validate_cash_rows(&source), Err(InvalidSnapshot::Quote));
}

#[test]
fn okx_accepts_own_and_binance_prices_and_values_usdt_at_one() {
    let source = CashSnapshot {
        exchange: Venue::Okx,
        account_id: "test".into(),
        now_ms: NOW,
        snapshot: json!({
            "schema_version": 1, "scope_version": "bn-okx-wallets-v1", "exchange": "OKX",
            "account_id": "test", "wallets": ["trading", "funding"],
            "capture_start_ms": NOW, "capture_end_ms": NOW, "status": "complete",
            "sources": [
                {"wallet": "trading", "status": "complete"},
                {"wallet": "funding", "status": "complete"}
            ],
            "rows": [
                {"wallet": "trading", "asset": "BTC", "account_id": "test", "exchange": "OKX",
                 "quantity": -2, "quote": quote("OKX", "BTC-USDT_OKX.SPOT")},
                {"wallet": "funding", "asset": "BTC", "account_id": "test", "exchange": "OKX",
                 "quantity": "1", "quote": quote("BN", "BTC-USDT_BN.SPOT")},
                {"wallet": "funding", "asset": "USDT", "account_id": "test", "exchange": "OKX",
                 "quantity": "25"}
            ],
        }),
    };
    let rows = validate_cash_rows(&source).unwrap();
    assert_eq!(rows[0].quantity.to_string(), "-2");
    assert_eq!(rows[2].price.to_string(), "1");
}

#[test]
fn dust_reference_is_limited_to_fresh_unleveraged_spot_residuals() {
    let mut source = binance();
    source.snapshot["rows"][0] = json!({
        "wallet":"spot", "asset":"HEI", "account_id":"test", "exchange":"BN",
        "quantity":"0.0661", "equity":"0.0661", "liabilities":"0", "unrealized_pnl":"0",
        "quote":{"asset":"HEI","exchange":"KC","inst_code":"HEI-USDT_KC.SPOT",
                 "kind":"dust_reference","price":"0.008","upper_price":"0.01",
                 "exchange_ms":NOW,"received_ms":NOW}
    });
    assert_eq!(validate_cash_rows(&source).unwrap()[0].price.to_string(), "0.008");
    for (field, bad) in [("quantity", json!("10")), ("liabilities", json!("0.01")),
                        ("equity", json!("-0.0661")), ("unrealized_pnl", json!("1")),
                        ("wallet", json!("funding"))] {
        let original = source.snapshot["rows"][0][field].clone();
        source.snapshot["rows"][0][field] = bad;
        assert!(validate_cash_rows(&source).is_err());
        source.snapshot["rows"][0][field] = original;
    }
    source.snapshot["rows"][0]["quantity"] = json!("10");
    source.snapshot["rows"][0]["equity"] = json!("10");
    assert!(validate_cash_rows(&source).is_err());
    source.snapshot["rows"][0]["quantity"] = json!("0.0661");
    source.snapshot["rows"][0]["equity"] = json!("0.0661");
    source.snapshot["rows"][0]["quote"]["received_ms"] = json!(NOW - 600_001);
    assert!(validate_cash_rows(&source).is_err());
}
