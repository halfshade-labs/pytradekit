//! Binance public-market messages and subscriptions over the bounded WebSocket transport.
use crate::Result;
use serde_json::{json, Value};
use std::net::SocketAddr;
use tungstenite::{client::IntoClientRequest, Message};

mod wire;
mod htx;
mod okx;
use wire::Wire;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tungstenite::handshake::client::Request;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum SpotVenue {
    #[serde(rename = "HTX")]
    Htx,
    #[serde(rename = "OKX")]
    Okx,
}

/// The control plane provides the existing CEA symbol and the PTK-converted
/// venue instrument together. The receiving adapter checks both routing fields.
pub type SpotInstruments = BTreeMap<String, String>;
const MAX_SPOT_PRICE_TEXT: usize = 128;

impl SpotVenue {
    pub fn name(self) -> &'static str {
        match self { Self::Htx => "HTX", Self::Okx => "OKX" }
    }

    pub(crate) fn max_quote_rows(self) -> usize {
        match self { Self::Htx => 1, Self::Okx => okx::MAX_TICKER_ROWS }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpotQuote {
    pub symbol: String,
    pub bid: String,
    pub ask: String,
    pub source_ms: i64,
    pub receive_ms: i64,
    pub sequence: Option<i64>,
}

pub(crate) enum SpotReception {
    Idle,
    Acknowledged,
    Quotes(Vec<SpotQuote>),
}

pub(crate) enum SpotSocket {
    Htx(htx::Socket),
    Okx(okx::Socket),
}

impl SpotSocket {
    pub(crate) fn validate(venue: SpotVenue, address: SocketAddr, uri: &str, instruments: &SpotInstruments) -> Result<()> {
        match venue {
            SpotVenue::Htx => htx::request(address, uri).and_then(|_| htx::validate_instruments(instruments)),
            SpotVenue::Okx => okx::request(address, uri).and_then(|_| okx::validate_instruments(instruments)),
        }
    }

    pub(crate) fn connect(venue: SpotVenue, address: SocketAddr, uri: &str, instruments: &SpotInstruments) -> Result<Self> {
        match venue {
            SpotVenue::Htx => htx::Socket::connect(address, uri, instruments).map(Self::Htx),
            SpotVenue::Okx => okx::Socket::connect(address, uri, instruments).map(Self::Okx),
        }
    }

    pub(crate) fn receive(&mut self, receive_ms: impl FnOnce() -> i64) -> Result<SpotReception> {
        match self {
            Self::Htx(socket) => socket.receive(receive_ms),
            Self::Okx(socket) => socket.receive(receive_ms),
        }
    }

    pub(crate) fn close(self) -> Result<()> {
        match self {
            Self::Htx(socket) => socket.close(),
            Self::Okx(socket) => socket.close(),
        }
    }
}

fn spot_request(address: SocketAddr, uri: &str, approve: impl FnOnce(&tungstenite::http::Uri) -> bool) -> Result<Request> {
    let request = uri.into_client_request().map_err(|_| "invalid public websocket endpoint URI")?;
    let uri = request.uri();
    if address.ip().is_loopback() && matches!(uri.scheme_str(), Some("ws" | "wss")) {
        return Ok(request);
    }
    if uri.scheme_str() != Some("wss") || uri.query().is_some()
        || uri.authority().is_some_and(|authority| authority.as_str().contains('@')) || !approve(uri)
    {
        return Err("unapproved public endpoint".into());
    }
    Ok(request)
}

fn validate_instruments(instruments: &SpotInstruments, valid: impl Fn(&str, &str) -> bool) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    if instruments.len() > crate::MAX_SYMBOLS
        || instruments.iter().any(|(symbol, instrument)| {
            !crate::symbol_valid(symbol) || !valid(symbol, instrument) || !seen.insert(instrument)
        })
    {
        return Err("invalid public spot targets".into());
    }
    Ok(())
}

pub enum Reception { Event(Value), Idle }

pub(crate) enum TextDecode { Received, Failed }
pub(crate) enum ReceiveFailure { Wire, PeerClose, Protocol }

pub struct PublicSocket {
    wire: Wire,
    pending: Option<u64>,
    pub messages: u64,
    pub bytes: u64,
}
impl PublicSocket {
    /// Address resolution and allowed endpoint policy belong to explicit control.
    /// A supplied loopback address permits real offline framing/TLS fixtures.
    pub fn connect(address: SocketAddr, uri: &str) -> Result<Self> {
        Self::connect_with(address,uri,None,false)
    }
    pub(crate) fn connect_perpetual(address: SocketAddr, uri: &str) -> Result<Self> {
        Self::connect_with(address,uri,None,true)
    }
    pub(crate) fn connect_timed(address: SocketAddr, uri: &str, budget: std::time::Duration, buffered_tls: bool) -> Result<Self> {
        Self::validate_endpoint(address, uri)?;
        let request = uri.into_client_request().map_err(|error| error.to_string())?;
        let wire = Wire::connect_timed(address, request, None, budget, buffered_tls)?;
        Ok(Self { wire, pending: None, messages: 0, bytes: 0 })
    }
    /// Offline TLS fixtures can trust their ephemeral CA only on loopback.
    /// Certificate and hostname validation remain enabled.
    pub fn connect_loopback_with_ca(address: SocketAddr,uri: &str,ca_pem: &[u8])->Result<Self> {
        if !address.ip().is_loopback() {return Err("fixture CA requires loopback address".into())}
        let certificate=native_tls::Certificate::from_pem(ca_pem).map_err(|e|e.to_string())?;
        let tls=native_tls::TlsConnector::builder().add_root_certificate(certificate).build().map_err(|e|e.to_string())?;
        Self::connect_with(address,uri,Some(tungstenite::Connector::NativeTls(tls)),true)
    }
    pub fn validate_endpoint(address: SocketAddr, uri: &str) -> Result<()> {
        let request = uri
            .into_client_request()
            .map_err(|_| "invalid public websocket endpoint URI")?;
        let host = request.uri().host().ok_or("missing public endpoint host")?;
        let approved_public = request.uri().scheme_str() == Some("wss")
            && matches!(host, "fstream.binance.com" | "stream.binance.com");
        if !approved_public && !address.ip().is_loopback() {
            return Err("unapproved public endpoint".into());
        }
        if !matches!(request.uri().scheme_str(), Some("ws" | "wss")) {
            return Err("unsupported public websocket endpoint scheme".into());
        }
        Ok(())
    }
    fn connect_with(address:SocketAddr,uri:&str,connector:Option<tungstenite::Connector>,buffered_tls:bool)->Result<Self> {
        Self::validate_endpoint(address, uri)?;
        let request = uri.into_client_request().map_err(|error| error.to_string())?;
        let wire = if buffered_tls {
            Wire::connect_buffered_tls(address, request, connector)?
        } else {
            Wire::connect(address, request, connector)?
        };
        Ok(Self { wire, pending: None, messages: 0, bytes: 0 })
    }
    pub fn subscribe(&mut self,request: u64,symbols: &[String]) -> Result<()> {
        self.subscribe_binance(request, symbols, false)
    }
    pub(crate) fn subscribe_binance(&mut self, request: u64, symbols: &[String], depth: bool) -> Result<()> {
        self.wire.send(|| {
            if self.pending.is_some() || symbols.len()>crate::MAX_SYMBOLS || symbols.iter().any(|s|!super::symbol_valid(s)) {
                return Err("invalid subscription or ACK outstanding".into());
            }
            let mut params: Vec<_> = symbols.iter().map(|s| format!("{}@bookTicker", s.to_ascii_lowercase())).collect();
            if depth {
                params.extend(symbols.iter().map(|s| format!("{}@depth5@100ms", s.to_ascii_lowercase())));
            }
            Ok(Message::Text(json!({"method":"SUBSCRIBE","params":params,"id":request}).to_string().into()))
        })?;
        self.pending=Some(request);Ok(())
    }
    pub(crate) fn ping_idle(&mut self) -> Result<()> {
        self.wire.send(|| Ok(Message::Ping(Default::default())))
    }
    /// ACK and keepalive are returned explicitly; no silent event consumption.
    pub fn receive(&mut self) -> Result<Value> {
        match self.receive_timeout()? { Reception::Event(value)=>Ok(value),Reception::Idle=>Err("physical receive timeout".into()) }
    }
    pub fn receive_timeout(&mut self) -> Result<Reception> {
        self.receive_timeout_observed(|_| {})
    }

    pub(crate) fn receive_timeout_observed(&mut self, observe: impl FnMut(TextDecode)) -> Result<Reception> {
        self.receive_timeout_classified(observe).map_err(|(_, error)| error)
    }
    pub(crate) fn receive_timeout_classified(
        &mut self,
        mut observe: impl FnMut(TextDecode),
    ) -> std::result::Result<Reception, (ReceiveFailure, String)> {
        let Some(message) = self.wire.read().map_err(|error| (ReceiveFailure::Wire, error))? else {
            return Ok(Reception::Idle);
        };
        let event = match message {
            Message::Text(raw)=>{
                self.messages+=1;self.bytes+=raw.len() as u64;
                observe(TextDecode::Received);
                let v: Value=crate::json::binance_value(raw.as_bytes()).map_err(|error| {
                    observe(TextDecode::Failed);
                    (ReceiveFailure::Protocol, error.to_string())
                })?;
                if let Some(id)=v.get("id").and_then(Value::as_u64) {
                    if self.pending!=Some(id) {return Err((ReceiveFailure::Protocol, "unknown subscription ACK".into()))}
                    if v.get("result")!=Some(&Value::Null) {return Err((ReceiveFailure::Protocol, "subscription rejected".into()))}
                    self.pending=None;return Ok(Reception::Event(json!({"type":"ack","id":id})));
                }
                // Move the already checked book into the envelope. Interpolating
                // a Value in json! would serialize its entire tree again.
                let mut event = json!({"type":"raw","payload":null});
                event["payload"] = v;
                event
            },
            Message::Ping(data)=>json!({"type":"ping","bytes":data.len()}),
            Message::Pong(data)=>json!({"type":"pong","bytes":data.len()}),
            Message::Close(_)=>return Err((ReceiveFailure::PeerClose, "physical connection closed".into())),
            _=>return Err((ReceiveFailure::Protocol, "unsupported public frame".into())),
        };
        Ok(Reception::Event(event))
    }
    pub fn close(mut self) -> Result<()> {
        self.wire.close()
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::PublicSocket;
    use std::net::SocketAddr;

    #[test]
    fn endpoint_policy_is_validated_without_opening_a_socket() {
        let loopback: SocketAddr = "127.0.0.1:9001".parse().unwrap();
        let public: SocketAddr = "1.1.1.1:443".parse().unwrap();
        assert!(PublicSocket::validate_endpoint(loopback, "ws://localhost:9001/feed").is_ok());
        assert!(PublicSocket::validate_endpoint(public, "wss://fstream.binance.com/ws").is_ok());
        assert!(PublicSocket::validate_endpoint(loopback, "not a uri").is_err());
        assert!(PublicSocket::validate_endpoint(public, "wss://example.com/feed").is_err());
        assert!(PublicSocket::validate_endpoint(loopback, "http://localhost/feed").is_err());
    }
}
