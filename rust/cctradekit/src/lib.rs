#![forbid(unsafe_code)]
//! CCTradeKit exposes the existing crates without wrapping their public types.

#[cfg(feature = "public-market")]
pub use ptk_public_market as public_market;

#[cfg(feature = "wallet-snapshot")]
pub use ptk_wallet_snapshot as wallet_snapshot;

#[cfg(test)]
mod tests {
    #[cfg(feature = "public-market")]
    #[test]
    fn market_types_interoperate() {
        let clock = super::public_market::Clock {
            wall_ms: 42,
            monotonic_ms: 7,
        };
        let original: ptk_public_market::Clock = clock;
        assert_eq!(original.monotonic_ms, 7);
    }

    #[cfg(feature = "wallet-snapshot")]
    #[test]
    fn wallet_types_interoperate() {
        let venue: ptk_wallet_snapshot::Venue = super::wallet_snapshot::Venue::Bn;
        assert!(matches!(venue, ptk_wallet_snapshot::Venue::Bn));
    }
}

#[cfg(all(test, feature = "public-market", feature = "wallet-snapshot"))]
#[test]
fn combined_features_preserve_market_limits_and_exact_wallet_strings() {
    use serde_json::{json, Value};
    use wallet_snapshot::{validate_cash_rows, CashSnapshot, Venue};

    // Cargo unifies serde_json features across all crates in this graph.
    assert!(serde_json::from_str::<Value>("1e1000").is_err());
    let now = 1_790_000_000_000;
    let quantity = "1.0000000000000000000000001";
    let source = CashSnapshot {
        exchange: Venue::Okx,
        account_id: "test".into(),
        now_ms: now,
        snapshot: json!({
            "schema_version": 1, "scope_version": "bn-okx-wallets-v1", "exchange": "OKX",
            "account_id": "test", "wallets": ["trading", "funding"],
            "capture_start_ms": now, "capture_end_ms": now, "status": "complete",
            "sources": [
                {"wallet": "trading", "status": "complete"},
                {"wallet": "funding", "status": "complete"}
            ],
            "rows": [{"wallet": "funding", "asset": "USDT", "account_id": "test",
                      "exchange": "OKX", "quantity": quantity}]
        }),
    };
    let rows = validate_cash_rows(&source).unwrap();
    assert_eq!(rows[0].quantity.to_string(), quantity);
}
