//! Opt-in recovery for a live socket delivering only delayed ticker batches.
use super::{Control, SpotQuote};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

#[derive(Default)]
pub(super) struct Recovery {
    limits: OnceLock<Limits>,
    next_ms: AtomicU64,
    count: AtomicU64,
}

struct Limits {
    age_ms: i64,
    span_ms: u64,
    cooldown_ms: u64,
}

impl Control {
    /// Enable once per runtime. A fresh row cancels the entire stale streak.
    /// Only a subscribed multi-instrument OKX ticker worker participates.
    pub fn enable_okx_stale_recovery(
        &self,
        age_ms: i64,
        span_ms: u64,
        cooldown_ms: u64,
    ) -> crate::Result<()> {
        if age_ms <= 0 || span_ms == 0 || cooldown_ms < span_ms {
            return Err("invalid OKX stale recovery limits".into());
        }
        self.okx_recovery
            .limits
            .set(Limits {
                age_ms,
                span_ms,
                cooldown_ms,
            })
            .map_err(|_| "OKX stale recovery already enabled".into())
    }

    pub fn okx_stale_reconnects(&self) -> Option<u64> {
        self.okx_recovery
            .limits
            .get()
            .map(|_| self.okx_recovery.count.load(Ordering::Relaxed))
    }
}

// Local to a single acknowledged connection. The cooldown is shared across
// generations and subscription changes, including retirement of an old worker.
#[derive(Default)]
pub(super) struct Streak {
    first: Option<(u64, String)>,
    multiple: bool,
    previous: u64,
}

impl Recovery {
    pub(super) fn observe(&self, streak: &mut Streak, rows: &[SpotQuote], now: u64) -> bool {
        let Some(limits) = self.limits.get() else {
            return false;
        };
        if rows.is_empty()
            || rows
                .iter()
                .any(|q| q.receive_ms.saturating_sub(q.source_ms) <= limits.age_ms)
        {
            *streak = Streak::default();
            return false;
        }
        if now
            .checked_sub(streak.previous)
            .is_none_or(|gap| gap > 10_000)
        {
            *streak = Streak::default();
        }
        streak.previous = now;
        let (start, symbol) = streak
            .first
            .get_or_insert_with(|| (now, rows[0].symbol.clone()));
        streak.multiple |= rows.iter().any(|q| q.symbol != *symbol);
        if !streak.multiple || now.saturating_sub(*start) < limits.span_ms {
            return false;
        }
        let reserved = self
            .next_ms
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                (now >= next).then(|| now.saturating_add(limits.cooldown_ms))
            });
        if reserved.is_err() {
            return false;
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn quote(name: &str, age: i64) -> SpotQuote {
        SpotQuote {
            symbol: name.into(),
            bid: "1".into(),
            ask: "2".into(),
            source_ms: 100_000 - age,
            receive_ms: 100_000,
            sequence: None,
        }
    }
    #[test]
    fn only_continuous_multi_symbol_staleness_recycles_a_generation() {
        let control = Control::default();
        let mut s = Streak::default();
        let r = &control.okx_recovery;
        let old = [quote("AAAUSDT", 1001), quote("BBBUSDT", 5000)];
        assert_eq!(control.okx_stale_reconnects(), None);
        assert!(!r.observe(&mut s, &old, 0));
        assert!(control.enable_okx_stale_recovery(0, 1, 1).is_err());
        control
            .enable_okx_stale_recovery(1000, 110_000, 240_000)
            .unwrap();
        assert!(control.enable_okx_stale_recovery(1, 1, 1).is_err());
        for i in 1..=14 {
            assert!(!r.observe(&mut s, &old[..1], i * 10000));
        }
        for age in [1000, -1] {
            assert!(!r.observe(
                &mut s,
                &[quote("AAAUSDT", 1001), quote("BBBUSDT", age)],
                140000
            ));
        }
        for i in 15..=25 {
            assert!(!r.observe(&mut s, &old, i * 10000));
        }
        for i in 27..=37 {
            assert!(!r.observe(&mut s, &old, i * 10000));
        }
        assert!(r.observe(&mut s, &old, 380000));
        s = Streak::default();
        for i in 39..62 {
            assert!(!r.observe(&mut s, &old, i * 10000));
        }
        assert!(r.observe(&mut s, &old, 620000));
        assert_eq!(control.okx_stale_reconnects(), Some(2));
    }

    #[test]
    fn acknowledged_okx_worker_reconnects_once_and_accepts_a_new_generation() {
        use super::super::{handoff_tests::empty_runtime, Endpoint, SpotSubscription, SpotVenue};
        use serde_json::json;
        use std::{
            net::TcpListener,
            thread,
            time::{Duration, Instant},
        };
        use tungstenite::Message;
        let mut runtime = empty_runtime();
        let control = runtime.control();
        control.enable_okx_stale_recovery(1000, 30, 60000).unwrap();
        assert!(control.enable_okx_stale_recovery(1000, 30, 60000).is_err());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        runtime.native_spot.insert(
            SpotVenue::Okx,
            SpotSubscription {
                endpoint: Endpoint {
                    address,
                    uri: format!("ws://{address}/fixture"),
                },
                instruments: [
                    ("ETHUSDT".into(), "ETH-USDT".into()),
                    ("BTCUSDT".into(), "BTC-USDT".into()),
                ]
                .into(),
            },
        );
        runtime
            .spawn_worker(0, true, false, Some(SpotVenue::Okx))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let poll = Duration::from_millis(5);
        let dial = || {
            let tcp = loop {
                assert!(Instant::now() < deadline, "ticker connection deadline");
                if let Ok((tcp, _)) = listener.accept() {
                    break tcp;
                }
                thread::sleep(poll);
            };
            tcp.set_nonblocking(false).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut socket = tungstenite::accept(tcp).unwrap();
            assert!(matches!(socket.read().unwrap(), Message::Text(_)));
            for symbol in ["ETH-USDT", "BTC-USDT"] {
                socket
                    .send(Message::Text(
                        json!({"event":"subscribe","arg":{"channel":"tickers","instId":symbol}})
                            .to_string()
                            .into(),
                    ))
                    .unwrap();
            }
            socket
        };
        let read =
            |runtime: &mut super::super::Runtime, field: &str, expected: serde_json::Value| loop {
                assert!(Instant::now() < deadline, "missing {field}={expected}");
                for row in runtime.recv(poll).unwrap() {
                    if row[field] == expected {
                        return row["generation"].as_u64().unwrap();
                    }
                }
            };
        let ticker = |id: &str, age: i64| {
            Message::Text(json!({"arg":{"channel":"tickers","instId":id},
            "data":[{"instId":id,"ts":(control.clock().wall_ms-age).to_string(),"bidPx":"1","askPx":"2"}]}).to_string().into())
        };
        let mut first = dial();
        let g = read(&mut runtime, "connected", json!(true));
        first.send(ticker("BTC-USDT", 5000)).unwrap();
        assert_eq!(read(&mut runtime, "type", json!("native_spot_quote")), g);
        thread::sleep(Duration::from_millis(60));
        first.send(ticker("ETH-USDT", 5000)).unwrap();
        assert_eq!(read(&mut runtime, "connected", json!(false)), g);
        let mut second = dial();
        let new = read(&mut runtime, "connected", json!(true));
        assert!(new > g);
        second.send(ticker("ETH-USDT", 0)).unwrap();
        assert_eq!(read(&mut runtime, "type", json!("native_spot_quote")), new);
        assert_eq!(control.okx_stale_reconnects(), Some(1));
        runtime.shutdown().unwrap();
    }
}
