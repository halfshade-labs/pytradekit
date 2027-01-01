//! Same-generation USD-M bookTicker corroboration. Never carry a reference
//! across a reconnect or reissue an old snapshot with a new receive clock.
use super::spot_depth::{levels, matches_top, number};
use crate::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const BAD: &str = "invalid combined perpetual stream";
const ANCHOR: &str = "_ptk_perp_depth5_book_ms";

pub(super) fn combined_uri(endpoint: &super::Endpoint) -> Result<String> {
    if !endpoint.address.ip().is_loopback() && super::spot_dns::Route::perpetual(endpoint).is_none()
    {
        return Err("unapproved combined perpetual route".into());
    }
    let base = endpoint.uri.strip_suffix("/ws").ok_or(BAD)?;
    Ok(format!("{base}/stream"))
}

#[derive(Default)]
struct State {
    book: Option<(Value, i64)>,
    sequence: i64,
    event: i64,
    transaction: i64,
    received: i64,
}

pub(super) struct Books(BTreeMap<String, State>);

impl Books {
    pub(super) fn new(symbols: &[String]) -> Self {
        Self(
            symbols
                .iter()
                .map(|name| (name.clone(), State::default()))
                .collect(),
        )
    }

    pub(super) fn accept(&mut self, mut envelope: Value, received: i64) -> Result<Option<Value>> {
        if received <= 0 || envelope.as_object().is_none_or(|v| v.len() != 2) {
            return Err(BAD.into());
        }
        let data = envelope.get_mut("data").ok_or(BAD)?.take();
        let name = data["s"].as_str().ok_or(BAD)?;
        let row = self.0.get_mut(name).ok_or(BAD)?;
        let (symbol, stream) = envelope["stream"]
            .as_str()
            .and_then(|s| s.split_once('@'))
            .ok_or(BAD)?;
        let depth = match (stream, data["e"].as_str()) {
            ("depth5@100ms", Some("depthUpdate")) => true,
            ("bookTicker", Some("bookTicker")) => false,
            _ => return Err(BAD.into()),
        };
        if symbol != name.to_ascii_lowercase()
            || data.get("ps").is_some_and(|v| v != name)
            || data
                .as_object()
                .is_none_or(|obj| obj.keys().any(|k| k.starts_with("_ptk_")))
        {
            return Err(BAD.into());
        }
        let id = data["u"].as_i64().filter(|v| *v > 0).ok_or(BAD)?;
        let event = data["E"].as_i64().filter(|v| *v > 0).ok_or(BAD)?;
        let transaction = data["T"].as_i64().filter(|v| *v > 0).ok_or(BAD)?;
        let top = if depth {
            if !data["U"].as_i64().is_some_and(|v| v > 0 && v <= id)
                || !data["pu"].as_i64().is_some_and(|v| v >= 0 && v < id)
            {
                return Err(BAD.into());
            }
            let bid = levels(&data["b"], true)?;
            let ask = levels(&data["a"], false)?;
            [&bid[0], &bid[1], &ask[0], &ask[1]]
        } else {
            crate::reject_numeric_bookticker_fields(&data)?;
            crate::checked_bookticker(&data, received, true)?;
            [&data["b"], &data["B"], &data["a"], &data["A"]]
        };
        if !number(top[0])?.compare(&number(top[2])?).is_lt() {
            return Err(BAD.into());
        }
        if id < row.sequence {
            return Ok(None);
        }
        let agrees = match &row.book {
            Some((book, _)) => matches_top(book, top)?,
            None => false,
        };
        if !agrees {
            row.book = None;
        }
        // Do not replay equal IDs. A conflict requires a newer primary.
        if id == row.sequence {
            return Ok(None);
        }
        row.sequence = id;
        if received < row.received
            || event < row.event
            || transaction < row.transaction
            || !crate::age_within(received, event)
            || !crate::age_within(received, transaction)
        {
            row.book = None;
            return Ok(None);
        }
        if !depth {
            row.book = Some((data.clone(), received));
            row.event = event;
            row.transaction = transaction;
            row.received = received;
            return Ok(Some(data));
        }
        let Some((_, at)) = &row.book else {
            return Ok(None);
        };
        row.event = event;
        row.transaction = transaction;
        row.received = received;
        Ok(Some(
            json!({"s":name,"u":id,"E":event,"T":transaction,"e":"depthUpdate",
            "b":top[0],"B":top[1],"a":top[2],"A":top[3],(ANCHOR):at}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const T: i64 = 1_800_000_000_000;
    fn book(id: i64) -> Value {
        json!({"stream":"aaausdt@bookTicker","data":{"e":"bookTicker","s":"AAAUSDT","u":id,"E":T,"T":T-1,"b":"10","B":"3","a":"11","A":"5"}})
    }
    fn depth(id: i64) -> Value {
        json!({"stream":"aaausdt@depth5@100ms","data":{"e":"depthUpdate","s":"AAAUSDT","U":id,"u":id,"pu":id-1,"E":T+1200,"T":T+1190,
            "b":[["10.0","3.00"],["9","1"]],"a":[["11","5"],["12","1"]]}})
    }
    fn fresh() -> Books {
        Books::new(&["AAAUSDT".into(), "BBBUSDT".into()])
    }
    #[test]
    fn corroboration_preserves_both_exchange_clocks_and_expires_in_queue() {
        let mut s = fresh();
        assert!(s.accept(book(1), T).unwrap().is_some());
        let mut row = s.accept(depth(2), T + 1203).unwrap().unwrap();
        assert_eq!(row[ANCHOR], T);
        assert_eq!(row["u"], 2);
        assert_eq!(row["E"], T + 1200);
        assert_eq!(row["T"], T + 1190);
        assert_eq!(row["b"], "10.0");
        assert_eq!(row["B"], "3.00");
        row[crate::RECEIVE] = json!(T + 1203);
        row["_ptk_ingress_monotonic_ms"] = json!(5);
        let clock = crate::Clock {
            wall_ms: T + 2190,
            monotonic_ms: 992,
        };
        assert!(crate::fresh(&row, clock));
        assert_eq!(
            crate::coverage_expiry(
                &row,
                crate::Clock {
                    wall_ms: T + 1203,
                    monotonic_ms: 5
                }
            ),
            Some(992)
        );
        assert!(!crate::fresh(
            &row,
            crate::Clock {
                wall_ms: T + 2191,
                monotonic_ms: 993
            }
        ));
        assert!(s.accept(depth(2), T + 1300).unwrap().is_none());
        assert!(s.accept(book(1), T + 1400).unwrap().is_none());
        assert!(fresh().accept(depth(3), T + 1203).unwrap().is_none());
    }
    #[test]
    fn mismatches_and_bad_clocks_disarm_until_new_primary() {
        for (path, value) in [
            ("/b/0/0", json!("9.5")),
            ("/b/0/1", json!("1")),
            ("/a/0/0", json!("11.1")),
            ("/a/0/1", json!("4")),
            ("/E", json!(T + 1202)),
            ("/T", json!(T)),
        ] {
            let mut s = fresh();
            s.accept(book(1), T).unwrap();
            let mut d = depth(2);
            *d["data"].pointer_mut(path).unwrap() = value;
            assert!(s.accept(d, T + 1201).unwrap().is_none());
            assert!(s.accept(depth(3), T + 1202).unwrap().is_none());
        }
        let mut s = fresh();
        s.accept(book(1), T).unwrap();
        let mut old = depth(2);
        old["data"]["T"] = json!(T - 2);
        old["data"]["E"] = json!(T);
        assert!(s.accept(old, T + 2).unwrap().is_none());
        assert!(s.accept(book(3), T + 3).unwrap().is_some());
        assert!(s.accept(depth(4), T + 1202).unwrap().is_some());
    }
    #[test]
    fn rejects_misrouting_malformed_levels_and_private_fields() {
        for (path, value) in [
            ("/stream", json!("bbbusdt@depth5@100ms")),
            ("/data/s", json!("BBBUSDT")),
            ("/data/e", json!("bookTicker")),
            ("/data/pu", json!(2)),
            ("/data/U", json!(3)),
            ("/data/T", Value::Null),
            ("/data/b/0/1", json!(3)),
            ("/data/a/0/0", json!("10")),
            ("/data/b/1/0", json!("10")),
            ("/data/b/1/1", json!("0")),
        ] {
            let mut d = depth(2);
            *d.pointer_mut(path).unwrap() = value;
            assert!(fresh().accept(d, T + 1201).is_err());
        }
        let mut b = book(1);
        b["data"][ANCHOR] = json!(T);
        assert!(fresh().accept(b, T).is_err());
    }
}
