//! Approved Binance public routes. Only the owning worker subscribes.
use super::Endpoint;
use crate::{transport::PublicSocket, Result};
use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};

const HOST: &str = "stream.binance.com";
const PERPETUAL: &str = "fstream.binance.com";
const MAX_PARALLEL: usize = 4;
const DIAL: Duration = Duration::from_millis(1200);
const DNS: Duration = Duration::from_millis(750);

/// Reject non-public destinations before any configured or resolved dial.
pub fn routable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && !matches!((a, b), (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _))
                && (a & 0xfff0) != 0x3ff0
        }
    }
}

struct State {
    preferred: SocketAddr,
    misses: usize,
    last: Option<SocketAddr>,
}

pub(super) struct Route {
    state: Mutex<State>,
    host: &'static str,
}

impl Route {
    pub fn new(endpoint: &Endpoint) -> Option<Self> {
        Self::for_host(endpoint, HOST)
    }

    pub fn perpetual(endpoint: &Endpoint) -> Option<Self> {
        Self::for_host(endpoint, PERPETUAL)
    }

    fn for_host(endpoint: &Endpoint, host: &'static str) -> Option<Self> {
        let port = endpoint.address.port();
        if !routable(endpoint.address.ip())
            || !(port == 443 || (host == HOST && port == 9443))
            || !(endpoint.uri == format!("wss://{host}:{port}/ws")
                || (port == 443 && endpoint.uri == format!("wss://{host}/ws")))
        {
            return None;
        }
        Some(Self {
            state: Mutex::new(State {
                preferred: endpoint.address,
                misses: 0,
                last: None,
            }),
            host,
        })
    }

    pub fn acknowledged(&self, address: SocketAddr) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| "Binance route unavailable")?;
        state.preferred = address;
        state.misses = 0;
        state.last = None;
        Ok(())
    }

    pub fn connect(
        &self,
        endpoint: &Endpoint,
        buffer_tls: bool,
    ) -> Result<(SocketAddr, PublicSocket)> {
        self.choose(
            |port| resolve(self.host, port),
            |address| PublicSocket::connect_timed(address, &endpoint.uri, DIAL, buffer_tls),
        )
    }

    fn choose<T: Send>(
        &self,
        lookup: impl FnOnce(u16) -> Vec<SocketAddr>,
        dial: impl Fn(SocketAddr) -> Result<T> + Sync,
    ) -> Result<(SocketAddr, T)> {
        // Spot state survives handoff. Each perpetual worker owns its own state.
        let mut state = self.state.lock().map_err(|_| "Binance route unavailable")?;
        let preferred = state.preferred;
        let port = preferred.port();
        state.misses = state.misses.saturating_add(1);
        // Keep the first failed perpetual dial and its recovery inside the
        // same configuration budget, leaving time for a real subscription ACK.
        let attempts = if self.host == PERPETUAL { 1 } else { 2 };
        if state.misses <= attempts {
            match dial(preferred) {
                Ok(socket) => {
                    state.last = Some(preferred);
                    return Ok((preferred, socket));
                }
                Err(error) if state.misses < attempts => return Err(error),
                Err(_) => {}
            }
        }
        let mut peers = Vec::new();
        for addr in lookup(port) {
            if addr.port() == port
                && routable(addr.ip())
                && addr != preferred
                && !peers.contains(&addr)
            {
                peers.push(addr);
            }
            if peers.len() == 32 {
                break;
            }
        }
        if !peers.is_empty() {
            let offset = (state.misses - attempts).wrapping_mul(MAX_PARALLEL) % peers.len();
            peers.rotate_left(offset);
            // Demote a fast handshake that never completed subscription.
            peers.sort_by_key(|addr| Some(*addr) == state.last);
            if peers.len() > 1 && peers.last().copied() == state.last {
                peers.pop();
            }
            peers.truncate(MAX_PARALLEL);
        }
        // Keep trying the previously trusted address even during DNS outages.
        if state.misses > attempts && (peers.is_empty() || (state.misses - attempts) % 2 == 0) {
            peers.truncate(MAX_PARALLEL - 1);
            peers.push(preferred);
        }
        let winner = race(&peers, dial)?;
        state.last = Some(winner.0);
        Ok(winner)
    }
}

fn resolve(host: &'static str, port: u16) -> Vec<SocketAddr> {
    // One outstanding libc call per approved host, even after timeout.
    // A stuck spot lookup must not block perpetual recovery.
    static SPOT_BUSY: Mutex<()> = Mutex::new(());
    static PERP_BUSY: Mutex<()> = Mutex::new(());
    let busy = if host == PERPETUAL {
        &PERP_BUSY
    } else {
        &SPOT_BUSY
    };
    let (tx, rx) = mpsc::sync_channel(1);
    if thread::Builder::new()
        .name("binance-dns".into())
        .spawn(move || {
            let Ok(_guard) = busy.try_lock() else { return };
            let peers = (host, port)
                .to_socket_addrs()
                .map(|rows| rows.take(64).collect())
                .unwrap_or_default();
            let _ = tx.send(peers);
        })
        .is_err()
    {
        return vec![];
    }
    rx.recv_timeout(DNS).unwrap_or_default()
}

fn race<T: Send>(
    peers: &[SocketAddr],
    dial: impl Fn(SocketAddr) -> Result<T> + Sync,
) -> Result<(SocketAddr, T)> {
    thread::scope(|scope| {
        let mut handles = Vec::new();
        let dial = &dial;
        for &address in peers {
            if let Ok(handle) = thread::Builder::new()
                .name("binance-wss".into())
                .spawn_scoped(scope, move || {
                    let start = Instant::now();
                    dial(address)
                        .ok()
                        .map(|socket| (start.elapsed(), address, socket))
                })
            {
                handles.push(handle);
            }
        }
        // Join every bounded handshake; drop losers without subscribing.
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .min_by_key(|row| row.0)
            .map(|(_, addr, socket)| (addr, socket))
            .ok_or_else(|| "no verified Binance endpoint".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    fn peer(id: u8) -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(8, 8, 4, id).into(), 443)
    }
    fn route() -> Route {
        Route::new(&Endpoint {
            address: peer(1),
            uri: format!("wss://{HOST}/ws"),
        })
        .unwrap()
    }
    fn no_dns(_: u16) -> Vec<SocketAddr> {
        panic!("unexpected resolution")
    }
    fn fail(_: SocketAddr) -> Result<()> {
        Err("failed".into())
    }

    #[test]
    fn configured_perpetual_worker_recovers_dead_pin_before_activation() {
        let mut runtime = super::super::handoff_tests::empty_runtime();
        let mut ep = Endpoint {
            address: peer(1),
            uri: "wss://fstream.binance.com/ws".into(),
        };
        assert!(runtime.worker_route(&ep, false, None).is_none());
        runtime.lifecycle.perpetual_recovery = true;
        runtime.lifecycle.probe_secondary = true;
        let route = runtime
            .worker_route(&ep, false, None)
            .expect("missing perpetual DNS recovery");
        let peers = |port| {
            assert_eq!(port, 443);
            vec![peer(1), "127.0.0.1:443".parse().unwrap(), peer(2)]
        };
        let calls = Mutex::new(Vec::new());
        let (live, _) = route
            .choose(peers, |addr| {
                calls.lock().unwrap().push(addr);
                if addr == peer(2) {
                    Ok(())
                } else {
                    fail(addr)
                }
            })
            .unwrap();
        assert_eq!(calls.into_inner().unwrap(), vec![peer(1), peer(2)]);
        assert_eq!(route.state.lock().unwrap().preferred, peer(1));
        route.acknowledged(live).unwrap();
        assert_eq!(route.choose(no_dns, |_| Ok(())).unwrap().0, peer(2));
        let replacement = runtime.worker_route(&ep, false, None).unwrap();
        assert_eq!(replacement.choose(no_dns, |_| Ok(())).unwrap().0, peer(1));
        assert!(runtime.worker_route(&ep, true, None).is_none());
        assert!(runtime
            .worker_route(&ep, true, Some(super::super::SpotVenue::Okx))
            .is_none());
        ep.uri = "wss://stream.binance.com/ws".into();
        assert!(runtime.worker_route(&ep, false, None).is_none());
        ep.uri = "wss://fstream.binance.com:9443/ws".into();
        ep.address.set_port(9443);
        assert!(runtime.worker_route(&ep, false, None).is_none());
    }

    #[test]
    fn perpetual_dns_failure_preserves_backoff_and_does_not_trust_unacknowledged_peers() {
        let ep = Endpoint {
            address: peer(1),
            uri: "wss://fstream.binance.com:443/ws".into(),
        };
        let r = Route::perpetual(&ep).unwrap();
        assert_eq!(r.host, "fstream.binance.com");
        assert!(r.choose(|_| vec![], fail).is_err());
        let peers = |_| vec![peer(2), peer(3)];
        let (unconfirmed, _) = r
            .choose(peers, |a| if a == peer(2) { Ok(()) } else { fail(a) })
            .unwrap();
        assert_eq!(unconfirmed, peer(2));
        assert_eq!(r.state.lock().unwrap().preferred, peer(1));
        let (next, _) = r
            .choose(peers, |a| {
                assert_ne!(a, unconfirmed);
                if a == peer(3) {
                    Ok(())
                } else {
                    fail(a)
                }
            })
            .unwrap();
        assert_eq!(next, peer(3));
        assert!(r.choose(|_| vec![], fail).is_err());
        assert_eq!(r.choose(|_| vec![], |_| Ok(())).unwrap().0, peer(1));
    }

    #[test]
    fn only_approved_spot_endpoints_opt_in() {
        let mut ep = Endpoint {
            address: peer(1),
            uri: "wss://fstream.binance.com/ws".into(),
        };
        assert!(Route::new(&ep).is_none());
        ep.uri = format!("wss://{HOST}:9443/ws");
        assert!(Route::new(&ep).is_none());
        ep.address.set_port(9443);
        assert!(Route::new(&ep).is_some());
        ep.address = "127.0.0.1:9443".parse().unwrap();
        assert!(Route::new(&ep).is_none());
    }

    #[test]
    fn failed_pin_refreshes_and_only_ack_updates_preference() {
        let r = route();
        assert!(r.choose(no_dns, fail).is_err());
        let peers = |_| {
            vec![
                peer(1),
                peer(2),
                peer(2),
                peer(3),
                peer(4),
                "127.0.0.1:443".parse().unwrap(),
                "[::1]:443".parse().unwrap(),
                SocketAddr::new(peer(5).ip(), 9443),
            ]
        };
        let seen = Mutex::new(Vec::new());
        let (addr, _) = r
            .choose(peers, |addr| {
                seen.lock().unwrap().push(addr);
                if addr == peer(1) || addr == peer(2) {
                    return fail(addr);
                }
                if addr == peer(3) {
                    thread::sleep(Duration::from_millis(30));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(addr, peer(4));
        let mut seen = seen.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, vec![peer(1), peer(2), peer(3), peer(4)]);
        assert_eq!(r.state.lock().unwrap().preferred, peer(1));
        let next = r
            .choose(peers, |a| if a == peer(3) { Ok(()) } else { fail(a) })
            .unwrap()
            .0;
        r.acknowledged(next).unwrap();
        assert_eq!(r.choose(no_dns, |_| Ok(())).unwrap().0, peer(3));
    }

    #[test]
    fn empty_dns_and_tls_failures_never_synthesize_a_socket() {
        let r = route();
        assert!(r.choose(no_dns, fail).is_err());
        assert!(r.choose(|_| vec![], fail).is_err());
        assert!(r.choose(|_| vec![peer(2)], fail).is_err());
        assert_eq!(r.choose(|_| vec![], |_| Ok(())).unwrap().0, peer(1));
    }

    #[test]
    fn bounded_batches_rotate_after_failures() {
        let r = route();
        assert!(r.choose(no_dns, fail).is_err());
        let peers = |_| (2..=10).map(peer).collect();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(r
            .choose(peers, |a| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                fail(a)
            })
            .is_err());
        assert_eq!(calls.into_inner(), MAX_PARALLEL + 1);
        assert_eq!(
            r.choose(peers, |a| if a == peer(6) { Ok(()) } else { fail(a) })
                .unwrap()
                .0,
            peer(6)
        );
    }
}
