//! One physical Binance spot connection. The depth stream is never an
//! independent owner. Only an advancing snapshot matching the last BBO
//! from this generation can supply an additional observation.
use crate::{PlainDecimal, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const BAD: &str = "invalid combined spot stream";
const INVALID: &str = "invalid spot depth snapshot";

pub(super) fn combined_uri(endpoint: &super::Endpoint) -> Result<String> {
    if !endpoint.address.ip().is_loopback() && super::spot_dns::Route::new(endpoint).is_none() {
        return Err("unapproved combined spot route".into());
    }
    let base = endpoint
        .uri
        .strip_suffix("/ws")
        .ok_or("invalid combined spot endpoint")?;
    Ok(format!("{base}/stream"))
}

#[derive(Default)]
struct Symbol {
    book: Option<(Value, i64)>,
    unmatched: Option<([Value; 4], i64)>,
    last_primary: i64,
    last_depth: i64,
    last_emitted: i64,
}

pub(super) struct Books {
    streams: BTreeMap<String, (String, bool)>,
    symbols: BTreeMap<String, Symbol>,
}

pub(super) fn number(value: &Value) -> Result<PlainDecimal<'_>> {
    value
        .as_str()
        .filter(|v| v.len() <= 48)
        .and_then(PlainDecimal::parse)
        .filter(|n| n.positive)
        .ok_or_else(|| INVALID.into())
}

pub(super) fn levels(rows: &Value, bids: bool) -> Result<&[Value]> {
    let levels = rows
        .as_array()
        .filter(|v| (1..=5).contains(&v.len()))
        .ok_or(INVALID)?;
    let mut previous: Option<PlainDecimal<'_>> = None;
    for row in levels {
        let pair = row.as_array().filter(|v| v.len() == 2).ok_or(INVALID)?;
        let price = number(&pair[0])?;
        number(&pair[1])?;
        if let Some(old) = previous {
            let order = old.compare(&price);
            if !(if bids { order.is_gt() } else { order.is_lt() }) {
                return Err(INVALID.into());
            }
        }
        previous = Some(price);
    }
    Ok(levels[0].as_array().unwrap())
}

pub(super) fn matches_top(book: &Value, top: [&Value; 4]) -> Result<bool> {
    for (field, value) in ["b", "B", "a", "A"].into_iter().zip(top) {
        if !number(&book[field])?.compare(&number(value)?).is_eq() {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Books {
    pub(super) fn new(symbols: &[String]) -> Self {
        let mut streams = BTreeMap::new();
        let mut state = BTreeMap::new();
        for name in symbols {
            let lower = name.to_ascii_lowercase();
            streams.insert(format!("{lower}@bookTicker"), (name.clone(), false));
            streams.insert(format!("{lower}@depth5@100ms"), (name.clone(), true));
            state.insert(name.clone(), Symbol::default());
        }
        Self {
            streams,
            symbols: state,
        }
    }

    pub(super) fn accept(&mut self, mut envelope: Value, received: i64) -> Result<Option<Value>> {
        if received <= 0 || envelope.as_object().is_none_or(|obj| obj.len() != 2) {
            return Err(BAD.into());
        }
        let (name, depth) = self
            .streams
            .get(envelope["stream"].as_str().ok_or(BAD)?)
            .ok_or(BAD)?;
        let row = self.symbols.get_mut(name).ok_or(BAD)?;
        let data = envelope.get_mut("data").ok_or(BAD)?.take();
        if !depth {
            crate::reject_numeric_bookticker_fields(&data)?;
            let b = crate::checked_bookticker(&data, received, false)?;
            if b.symbol != name || b.sequence <= 0 || data.get("_ptk_depth5_book_ms").is_some() {
                return Err(BAD.into());
            }
            if b.sequence <= row.last_emitted || b.sequence <= row.last_primary {
                return Ok(None);
            }
            row.last_primary = b.sequence;
            if b.sequence < row.last_depth {
                // A reordered primary may corroborate the latest unconsumed
                // snapshot. Neither frame can be emitted, even on a match.
                // A newer conflicting primary cancels that corroboration.
                row.book = None;
                if let Some((top, at)) = &row.unmatched {
                    if b.provenance == "bn_spot_local_receive"
                        && (0..=1_000).contains(&(received - at))
                        && matches_top(&data, top.each_ref())?
                    {
                        row.book = Some((data, received));
                    }
                }
                return Ok(None);
            }
            row.unmatched = None;
            row.last_emitted = b.sequence;
            // A book with venue time must never gain receive-time eligibility
            // through a secondary stream lacking comparable venue time.
            row.book = (b.provenance == "bn_spot_local_receive").then(|| (data.clone(), received));
            return Ok(Some(data));
        }
        if data.as_object().is_none_or(|v| v.len() != 3) {
            return Err(INVALID.into());
        }
        let id = data["lastUpdateId"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(INVALID)?;
        let bid = levels(&data["bids"], true)?;
        let ask = levels(&data["asks"], false)?;
        if !number(&bid[0])?.compare(&number(&ask[0])?).is_lt() {
            return Err(INVALID.into());
        }
        if id <= row.last_depth {
            return Ok(None);
        }
        row.last_depth = id;
        row.unmatched = None;
        if id <= row.last_emitted {
            return Ok(None);
        }
        let top = [&bid[0], &bid[1], &ask[0], &ask[1]];
        let at = match &row.book {
            Some((_, at)) if received < *at => return Ok(None),
            Some((book, at)) if matches_top(book, top)? => *at,
            _ => {
                row.book = None;
                row.unmatched = Some((top.map(Value::clone), received));
                return Ok(None);
            }
        };
        // Emit the new physical snapshot's own strings and sequence. No
        // exchange timestamp is synthesized. Keep the original BBO clock
        // solely for measuring incremental availability in the owner.
        row.last_emitted = id;
        Ok(Some(
            json!({"s":name,"u":id,"b":bid[0],"B":bid[1],"a":ask[0],"A":ask[1],
                        "_ptk_depth5_book_ms":at}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const T: i64 = 1_800_000_000_000;
    fn book(id: i64) -> Value {
        json!({"stream":"aaausdt@bookTicker","data":{"s":"AAAUSDT","u":id,"b":"10","B":"3","a":"11","A":"5"}})
    }
    fn depth(id: i64) -> Value {
        json!({"stream":"aaausdt@depth5@100ms","data":{"lastUpdateId":id,
            "bids":[["10.0","3.00"],["9","1"]],"asks":[["11","5"],["12","1"]]}})
    }
    fn fresh() -> Books {
        Books::new(&["AAAUSDT".into(), "BBBUSDT".into()])
    }

    #[test]
    fn reordered_book_never_emits_until_a_new_matching_depth() {
        let mut source = fresh();
        let mut previous = book(10);
        previous["data"]["B"] = json!("4");
        assert!(source.accept(previous, T).unwrap().is_some());
        assert!(source.accept(depth(14), T + 900).unwrap().is_none());
        assert!(source.accept(book(12), T + 903).unwrap().is_none());
        assert!(source.accept(depth(14), T + 1100).unwrap().is_none());
        assert!(source.accept(book(12), T + 1200).unwrap().is_none());
        let quote = source.accept(depth(17), T + 1250).unwrap().unwrap();
        assert_eq!(quote["u"], 17);
        assert_eq!(quote["_ptk_depth5_book_ms"], T + 903);
        let tick = crate::parse_bookticker(&quote, T + 1250, false).unwrap();
        assert_eq!((tick.source_ms, tick.receive_ms), (T + 1250, T + 1250));
        assert!(source.accept(depth(17), T + 2251).unwrap().is_none());
    }

    #[test]
    fn reordering_is_bounded_by_time_source_sequence_and_generation() {
        for (delta, expected) in [(-1, false), (0, true), (1000, true), (1001, false)] {
            let mut source = fresh();
            assert!(source.accept(depth(20), T).unwrap().is_none());
            assert!(source.accept(book(18), T + delta).unwrap().is_none());
            assert_eq!(
                source.accept(depth(21), T + 1002).unwrap().is_some(),
                expected
            );
        }
        for field in ["E", "T"] {
            let mut source = fresh();
            source.accept(depth(20), T).unwrap();
            let mut timed = book(19);
            timed["data"][field] = json!(T - 9000);
            assert!(source.accept(timed, T + 1).unwrap().is_none());
            assert!(source.accept(depth(21), T + 2).unwrap().is_none());
        }
        let mut source = fresh();
        source.accept(book(10), T).unwrap();
        let mut changed = depth(14);
        changed["data"]["asks"][0][1] = json!("7");
        source.accept(changed, T + 10).unwrap();
        source.accept(depth(18), T + 20).unwrap();
        for id in [10, 9] {
            assert!(source.accept(book(id), T + 21).unwrap().is_none());
        }
        assert!(source.accept(depth(19), T + 22).unwrap().is_none());
        assert!(source.accept(book(17), T + 23).unwrap().is_none());
        let mut other = depth(22);
        other["stream"] = json!("bbbusdt@depth5@100ms");
        assert!(source.accept(other, T + 24).unwrap().is_none());
        assert!(fresh().accept(depth(22), T + 24).unwrap().is_none());
    }

    #[test]
    fn newer_conflicting_books_or_depth_cancel_reordered_evidence() {
        for field in ["b", "B", "a", "A"] {
            let mut source = fresh();
            source.accept(depth(20), T).unwrap();
            source.accept(book(16), T + 1).unwrap();
            let mut changed = book(18);
            changed["data"][field] = json!("10.5");
            assert!(source.accept(changed, T + 2).unwrap().is_none());
            for id in [16, 17, 18] {
                assert!(source.accept(book(id), T + 3).unwrap().is_none());
            }
            assert!(source.accept(depth(21), T + 4).unwrap().is_none());
        }
        let mut source = fresh();
        source.accept(depth(20), T).unwrap();
        source.accept(book(19), T + 1).unwrap();
        let mut changed = depth(21);
        changed["data"]["asks"][0][1] = json!("7");
        assert!(source.accept(changed, T + 2).unwrap().is_none());
        assert!(source.accept(depth(22), T + 3).unwrap().is_none());
        assert!(source.accept(book(23), T + 4).unwrap().is_some());
    }

    #[test]
    fn genuine_depth_advances_once_without_retiming_the_book() {
        let mut source = fresh();
        let primary = source.accept(book(10), T).unwrap().unwrap();
        assert_eq!(primary, book(10)["data"]);
        assert!(source.accept(depth(10), T + 1200).unwrap().is_none());
        let quote = source.accept(depth(11), T + 1201).unwrap().unwrap();
        assert_eq!(quote["u"], 11);
        assert_eq!(quote["b"], "10.0");
        assert_eq!(quote["_ptk_depth5_book_ms"], T);
        let tick = crate::parse_bookticker(&quote, T + 1201, false).unwrap();
        assert_eq!((tick.source_ms, tick.receive_ms), (T + 1201, T + 1201));
        assert_eq!(tick.provenance, "bn_spot_local_receive");
        assert!(source.accept(depth(11), T + 3000).unwrap().is_none());
        assert!(source.accept(book(10), T + 3100).unwrap().is_none());
        assert!(source.accept(depth(9), T + 3200).unwrap().is_none());
        assert!(source.accept(book(12), T + 3201).unwrap().is_some());
        assert_eq!(
            source.accept(depth(13), T + 3202).unwrap().unwrap()["_ptk_depth5_book_ms"],
            T + 3201
        );
    }

    #[test]
    fn mismatching_snapshot_requires_a_new_book_and_a_later_snapshot() {
        for field in ["bids", "asks"] {
            for index in 0..2 {
                let mut source = fresh();
                source.accept(book(10), T).unwrap();
                let mut changed = depth(11);
                changed["data"][field][0][index] = json!(if index == 1 { "15" } else { "10.5" });
                assert!(source.accept(changed, T + 1).unwrap().is_none());
                assert!(source.accept(depth(12), T + 2).unwrap().is_none());
                assert!(source.accept(book(13), T + 3).unwrap().is_some());
                assert!(source.accept(depth(14), T + 4).unwrap().is_some());
            }
        }
    }

    #[test]
    fn never_cross_symbols_or_reconnect_boundaries() {
        let mut source = fresh();
        source.accept(book(10), T).unwrap();
        let mut other = depth(11);
        other["stream"] = json!("bbbusdt@depth5@100ms");
        assert!(source.accept(other, T + 1).unwrap().is_none());
        assert!(fresh().accept(depth(12), T + 2).unwrap().is_none());
        let mut spoof = book(15);
        spoof["data"]["s"] = json!("BBBUSDT");
        assert!(source.accept(spoof, T + 3).is_err());
        let mut forged = book(16);
        forged["data"]["_ptk_depth5_book_ms"] = json!(T);
        assert!(source.accept(forged, T + 4).is_err());
    }

    #[test]
    fn invalid_depth_cannot_supply_a_quote() {
        for (path, bad) in [
            ("/data/bids/0/0", json!(10)),
            ("/data/asks/1/0", json!("10")),
            ("/data/bids/1/1", json!("0")),
            ("/data/bids/0/0", json!("11")),
            ("/data/lastUpdateId", json!(-1)),
            ("/data/asks", json!([])),
            ("/data/bids/0", json!(["10", "3", "x"])),
            ("/stream", json!("xx@depth5@100ms")),
        ] {
            let mut source = fresh();
            source.accept(book(10), T).unwrap();
            let mut invalid = depth(12);
            *invalid.pointer_mut(path).unwrap() = bad;
            assert!(source.accept(invalid, T + 1).is_err(), "{path}");
        }
    }

    #[test]
    fn late_books_and_exchange_clocks_do_not_enable_depth() {
        let mut source = fresh();
        assert!(source.accept(depth(20), T).unwrap().is_none());
        assert!(source.accept(book(19), T + 1).unwrap().is_none());
        let mut timed = book(21);
        timed["data"]["E"] = json!(T - 9000);
        assert!(source.accept(timed, T + 2).unwrap().is_some());
        assert!(source.accept(depth(22), T + 3).unwrap().is_none());
        assert!(source.accept(book(23), T + 4).unwrap().is_some());
        assert!(source.accept(depth(24), T + 2).unwrap().is_none());
        assert!(source.accept(depth(24), T + 5).unwrap().is_none());
    }

    #[test]
    fn worker_delivers_only_acknowledged_matching_spot_snapshots() {
        use crate::runtime::{Endpoint, Runtime, Settings, SpotProbe};
        use std::{
            net::TcpListener,
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        };
        use tungstenite::{
            handshake::server::{Request, Response},
            Message,
        };
        let deadline = Duration::from_secs(5);
        let mut peers = Vec::new();
        let mut peer = |spot: bool| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (stop, done) = mpsc::channel();
            peers.push((
                stop,
                thread::spawn(move || {
                    let (stream, _) = listener.accept().unwrap();
                    stream.set_read_timeout(Some(deadline)).unwrap();
                    let mut socket =
                        tungstenite::accept_hdr(stream, |req: &Request, resp: Response| {
                            assert_eq!(req.uri().path(), if spot { "/stream" } else { "/ws" });
                            Ok(resp)
                        })
                        .unwrap();
                    let sub: Value =
                        serde_json::from_str(&socket.read().unwrap().into_text().unwrap()).unwrap();
                    assert_eq!(
                        sub["params"],
                        if spot {
                            json!(["aaausdt@bookTicker", "aaausdt@depth5@100ms"])
                        } else {
                            json!(["aaausdt@bookTicker"])
                        }
                    );
                    let mut send = |value: Value| {
                        socket
                            .send(Message::Text(value.to_string().into()))
                            .unwrap()
                    };
                    send(json!({"id":sub["id"],"result":null}));
                    if spot {
                        for frame in [depth(1), book(2), depth(2), depth(3), depth(3), book(4)] {
                            send(frame)
                        }
                    }
                    let _ = done.recv_timeout(deadline);
                }),
            ));
            Endpoint {
                address,
                uri: format!("ws://localhost:{}/ws", address.port()),
            }
        };
        let settings = Settings {
            session: "spot-depth".into(),
            mode: "single".into(),
            perpetual: peer(false),
            spot: peer(true),
            perpetual_symbols: vec!["AAAUSDT".into()],
            spot_symbols: vec!["AAAUSDT".into()],
            fixture_wall_ms: Some(T),
            fixture_backup_endpoint: None,
        };
        let mut runtime = Runtime::start_configured_with_spot_depth(
            settings,
            Default::default(),
            SpotProbe::ReceiveStages,
        )
        .unwrap();
        let mut frames = Vec::new();
        let until = Instant::now() + deadline;
        while frames.len() < 3 {
            assert!(Instant::now() < until);
            frames.extend(
                runtime
                    .recv(Duration::from_millis(20))
                    .unwrap()
                    .into_iter()
                    .filter(|row| row["type"] == "spot_raw"),
            );
        }
        assert_eq!(
            frames
                .iter()
                .map(|v| v["payload"]["u"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(
            frames[1]["payload"]["_ptk_depth5_book_ms"],
            frames[0]["receive_ms"]
        );
        assert_eq!(frames[1]["token"], frames[0]["token"]);
        assert_eq!(frames[0]["generation"], frames[1]["generation"]);
        assert!(frames[2]["payload"].get("_ptk_depth5_book_ms").is_none());
        runtime.request_handoff_shutdown().unwrap();
        while !runtime.handoff_shutdown_ready().unwrap() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(1));
        }
        runtime.shutdown().unwrap();
        for (stop, join) in peers {
            let _ = stop.send(());
            join.join().unwrap();
        }
    }
}
