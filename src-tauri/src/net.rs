//! Outbound HTTP client factory — the ONE place every `ureq` agent is built.
//!
//! ## Why this exists (broken-IPv6 networks, 2026-12-26)
//!
//! Some machines get IPv6 addresses and a default IPv6 route from a router
//! advertisement while IPv6 is actually blackholed upstream: a TCP connect to
//! an IPv6 target never completes (no SYN-ACK, no RST). Browsers survive this
//! with "happy eyeballs" (RFC 8305): they start the preferred-family attempt,
//! and if it has not connected after ~250 ms they start the other family in
//! parallel and keep whichever connects first.
//!
//! Plain `ureq` 2.12 does not. `stream::connect_host` walks the resolved
//! addresses *sequentially* (OS order, so IPv6 first) and gives each one
//! half of the remaining connect budget (default `timeout_connect` = 30 s):
//! the first IPv6 address alone burns 15 s, the second 7.5 s, and only then
//! is IPv4 tried. Any request with an overall `.timeout()` shorter than that
//! dies — and ureq words the expired deadline as
//! `timed out reading response` (its `time_until_deadline` helper is shared by
//! the connect loop and the read path), which is why the logs looked like a
//! read stall when the failure was in fact the connect phase.
//!
//! ## Design
//!
//! ureq 2 exposes no TCP-connector hook, only a [`ureq::Resolver`]. The
//! resolver is called right before ureq connects, with the netloc it is about
//! to dial, so [`HappyEyeballsResolver`] does the family race there:
//!
//! 1. resolve with the OS resolver (keeps RFC 6724 destination ordering);
//! 2. interleave the families, starting with the OS-preferred one
//!    ([`interleave_families`], RFC 8305 §4);
//! 3. race TCP connects over that list with a [`ATTEMPT_DELAY`] stagger — an
//!    attempt starts when the previous one failed or the delay elapsed
//!    ([`race_connect`]);
//! 4. return the list with the address that connected first moved to the
//!    front ([`winner_first`]). ureq then dials the proven-reachable address
//!    immediately. The probe socket is dropped (one extra TCP handshake per
//!    new connection — agents are not pooled across calls today, see below).
//!
//! If no address connects within [`CONNECT_TIMEOUT`] the interleaved list is
//! returned unchanged and ureq produces its own real connect error.
//! Single-address netlocs (literal IPs, localhost CDP) skip the race.
//!
//! ## Known limit (documented decision)
//!
//! The race covers the TCP connect only. A path where the IPv6 SYN handshake
//! succeeds and the connection then stalls (PMTU blackhole on the TLS
//! ServerHello) is not failed over: that would need a per-attempt retry on
//! the first response byte inside ureq's request loop, which ureq 2 does not
//! expose. The observed incident was a pure connect blackhole.
//!
//! ## Pooling
//!
//! [`agent`] builds a fresh agent per call, exactly like `ureq::get` did
//! before (no idle-connection reuse across calls), so this change does not
//! introduce stale-keep-alive failures on non-retryable POSTs.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// RFC 8305 "Connection Attempt Delay" (recommended 250 ms).
pub const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Connect budget for one new connection (race + ureq's own dial). The
/// winner of the race is dialed again immediately, so in practice the
/// connect phase costs one RTT plus at most one stagger step per dead address.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Builder every outbound agent starts from: happy-eyeballs resolver +
/// bounded connect phase. Call sites add their own overall `.timeout()`,
/// redirect policy, etc.
pub fn agent_builder() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .resolver(HappyEyeballsResolver::system())
        .timeout_connect(CONNECT_TIMEOUT)
}

/// Default agent for one-off requests (replaces `ureq::get` / `ureq::post`).
pub fn agent() -> ureq::Agent {
    agent_builder().build()
}

/// Name lookup used by the resolver. A plain fn pointer so tests can inject a
/// deterministic address list (e.g. an unreachable address before a live
/// local listener) without touching DNS.
pub type LookupFn = fn(&str) -> io::Result<Vec<SocketAddr>>;

fn system_lookup(netloc: &str) -> io::Result<Vec<SocketAddr>> {
    netloc.to_socket_addrs().map(Iterator::collect)
}

/// ureq resolver that orders the resolved addresses so the first one is
/// known to accept a TCP connection (see module docs).
#[derive(Clone, Copy)]
pub struct HappyEyeballsResolver {
    lookup: LookupFn,
    attempt_delay: Duration,
    race_timeout: Duration,
}

impl HappyEyeballsResolver {
    pub fn system() -> Self {
        Self::with_lookup(system_lookup)
    }

    pub fn with_lookup(lookup: LookupFn) -> Self {
        Self {
            lookup,
            attempt_delay: ATTEMPT_DELAY,
            race_timeout: CONNECT_TIMEOUT,
        }
    }
}

impl ureq::Resolver for HappyEyeballsResolver {
    fn resolve(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
        let addrs = interleave_families((self.lookup)(netloc)?);
        if addrs.len() < 2 {
            return Ok(addrs);
        }
        match race_connect(&addrs, self.attempt_delay, self.race_timeout) {
            Some(winner) => {
                if winner != addrs[0] {
                    crate::debug_log(&format!(
                        "net: {netloc}: first address unreachable, using {} ({})",
                        winner,
                        if winner.is_ipv4() { "IPv4" } else { "IPv6" }
                    ));
                }
                Ok(winner_first(addrs, winner))
            }
            None => {
                crate::debug_log(&format!(
                    "net: {netloc}: no address accepted a connection within {} ms",
                    self.race_timeout.as_millis()
                ));
                Ok(addrs)
            }
        }
    }
}

/// RFC 8305 §4 ordering: keep the OS order within each family, alternate
/// families starting with the family of the OS's first (preferred) address.
pub fn interleave_families(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return addrs;
    };
    let preferred_v6 = first.is_ipv6();
    let (mut preferred, mut other): (Vec<_>, Vec<_>) =
        addrs.into_iter().partition(|a| a.is_ipv6() == preferred_v6);
    let mut out = Vec::with_capacity(preferred.len() + other.len());
    preferred.reverse();
    other.reverse();
    loop {
        match (preferred.pop(), other.pop()) {
            (None, None) => break,
            (p, o) => out.extend(p.into_iter().chain(o)),
        }
    }
    out
}

/// Move `winner` to the front, keeping the relative order of the rest (they
/// remain ureq's fallbacks if the re-dial of the winner fails).
pub fn winner_first(mut addrs: Vec<SocketAddr>, winner: SocketAddr) -> Vec<SocketAddr> {
    if let Some(pos) = addrs.iter().position(|a| *a == winner) {
        let w = addrs.remove(pos);
        addrs.insert(0, w);
    }
    addrs
}

/// Staggered connect race over `addrs` (already in attempt order). Attempt
/// `i + 1` starts as soon as attempt `i` failed or `attempt_delay` elapsed,
/// whichever comes first; the first address to complete a TCP handshake
/// wins. Returns `None` when every attempt failed or `timeout` elapsed.
/// Losing attempts finish on their own (bounded by `timeout`) and are dropped.
pub fn race_connect(
    addrs: &[SocketAddr],
    attempt_delay: Duration,
    timeout: Duration,
) -> Option<SocketAddr> {
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::channel::<(usize, bool)>();
    let mut started = 0usize;
    let mut finished = 0usize;
    loop {
        let now = Instant::now();
        let remaining = deadline.checked_duration_since(now).filter(|d| !d.is_zero())?;
        if started < addrs.len() {
            let addr = addrs[started];
            let idx = started;
            let tx = tx.clone();
            thread::spawn(move || {
                let ok = TcpStream::connect_timeout(&addr, remaining).is_ok();
                let _ = tx.send((idx, ok));
            });
            started += 1;
        }
        let wait = if started < addrs.len() {
            attempt_delay.min(remaining)
        } else {
            remaining
        };
        match rx.recv_timeout(wait) {
            Ok((idx, true)) => return Some(addrs[idx]),
            Ok((_, false)) => {
                finished += 1;
                if finished == addrs.len() {
                    return None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if started == addrs.len() {
                    return None;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6, TcpListener};
    use std::sync::OnceLock;

    fn v4(last: u8) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, last), 443))
    }
    fn v6(last: u16) -> SocketAddr {
        SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last), 443, 0, 0))
    }

    #[test]
    fn interleave_alternates_starting_with_os_preferred_family() {
        let ordered = interleave_families(vec![v6(1), v6(2), v4(1), v4(2)]);
        assert_eq!(ordered, vec![v6(1), v4(1), v6(2), v4(2)]);
        let ordered = interleave_families(vec![v4(1), v6(1), v6(2), v6(3)]);
        assert_eq!(ordered, vec![v4(1), v6(1), v6(2), v6(3)]);
    }

    #[test]
    fn interleave_keeps_single_family_and_empty_lists_intact() {
        assert_eq!(interleave_families(vec![v4(1), v4(2)]), vec![v4(1), v4(2)]);
        assert!(interleave_families(vec![]).is_empty());
    }

    #[test]
    fn winner_first_moves_only_the_winner() {
        let ordered = winner_first(vec![v6(1), v4(1), v6(2), v4(2)], v4(1));
        assert_eq!(ordered, vec![v4(1), v6(1), v6(2), v4(2)]);
        // Unknown winner: unchanged.
        assert_eq!(winner_first(vec![v6(1), v4(1)], v4(9)), vec![v6(1), v4(1)]);
    }

    /// An address that never answers a SYN. 10.255.255.1 is private and,
    /// on typical hosts, unrouted beyond the default gateway, so the connect
    /// hangs (the broken-IPv6 shape). On hosts where it fails fast instead
    /// (ENETUNREACH), the fallback is exercised all the same.
    fn blackhole() -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 255, 255, 1), 9))
    }

    #[test]
    fn race_picks_the_live_address_behind_a_blackholed_one() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live = listener.local_addr().unwrap();
        let start = Instant::now();
        let winner = race_connect(&[blackhole(), live], ATTEMPT_DELAY, Duration::from_secs(5));
        assert_eq!(winner, Some(live));
        assert!(start.elapsed() < Duration::from_secs(2), "took {:?}", start.elapsed());
    }

    #[test]
    fn race_returns_none_when_nothing_connects() {
        // Bind then drop: the port is closed, connects are refused quickly.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let start = Instant::now();
        assert_eq!(race_connect(&[closed, closed], ATTEMPT_DELAY, Duration::from_secs(5)), None);
        // Windows retries a refused loopback connect for about 2 s; still under the 5 s the race is given.
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    // ── End-to-end through ureq: blackholed first address, live second ──

    static LIVE_ADDR: OnceLock<SocketAddr> = OnceLock::new();

    fn blackhole_then_live(_netloc: &str) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![blackhole(), *LIVE_ADDR.get().expect("listener bound")])
    }

    #[test]
    fn agent_request_falls_back_past_unreachable_address_quickly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        LIVE_ADDR.set(listener.local_addr().unwrap()).unwrap();
        thread::spawn(move || {
            // The race's probe connection arrives first and is closed
            // without a request; answer every connection that sends one.
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 1024];
                if matches!(stream.read(&mut buf), Ok(n) if n > 0) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
            }
        });

        let agent = agent_builder()
            .resolver(HappyEyeballsResolver::with_lookup(blackhole_then_live))
            .build();
        let start = Instant::now();
        let body = agent
            .get("http://dual-stack.example.test/healthz")
            .timeout(Duration::from_secs(5))
            .call()
            .expect("request must fall back to the live address")
            .into_string()
            .unwrap();
        assert_eq!(body, "ok");
        assert!(start.elapsed() < Duration::from_secs(2), "took {:?}", start.elapsed());
    }

    /// Contract: every outbound agent comes from this module, so no call
    /// site can silently bypass the happy-eyeballs resolver again.
    #[test]
    fn no_agent_is_built_outside_net_rs() {
        let forbidden = [
            concat!("ureq", "::get("),
            concat!("ureq", "::post("),
            concat!("ureq", "::put("),
            concat!("ureq", "::delete("),
            concat!("ureq", "::request("),
            concat!("ureq", "::agent("),
            concat!("ureq", "::AgentBuilder"),
            concat!("ureq", "::Agent::new"),
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && path.file_name().is_some_and(|n| n != "net.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        if forbidden.iter().any(|f| line.contains(f)) {
                            offenders.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
                        }
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "use crate::net::agent()/agent_builder():\n{}", offenders.join("\n"));
    }
}
