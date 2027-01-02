//! Picking a reachable address for a SQL Server instance enabled by Azure Arc.
//!
//! Arc machines are on-prem hosts. The DNS name Azure reports often does not
//! resolve from a laptop on another network segment (or off the domain), so a
//! connect tries every candidate address discovery stored — FQDN, short host
//! name, then the machine's usable IPs — and takes the first, in that order,
//! that answers. All candidates are probed at once with a short timeout, so
//! the wait is one timeout at most, not one per address.
//!
//! The network calls sit behind [`ReachProber`] so the selection logic is
//! testable without sockets.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::Duration;

use sqlly_core::ArcHostInfo;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_lang::outbound::{Feature, Verdict, admit};

/// SQL Server's default TCP port.
pub const DEFAULT_SQL_PORT: u16 = 1433;
/// SQL Server Browser's UDP port.
pub const SQL_BROWSER_PORT: u16 = 1434;
/// Per-probe timeout used by connects.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// The network calls [`resolve_arc_endpoint`] needs.
pub trait ReachProber: Sync {
    /// True when a TCP connection to `host:port` opens within `timeout`.
    fn tcp_open(&self, host: &str, port: u16, timeout: Duration) -> bool;
    /// The TCP port SQL Server Browser on `host` reports for `instance`.
    fn browser_port(&self, host: &str, instance: &str, timeout: Duration) -> Option<u16>;
}

/// The address a connect should use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArcEndpoint {
    /// The candidate that answered (a host name or an IP literal).
    pub host: String,
    pub port: u16,
}

/// Probes `info.candidates` and returns the first, in candidate order, that
/// answers:
///
/// - default instance, or any instance with a static port: TCP connect to
///   that port (1433 for a default instance without one);
/// - named instance without a static port: ask SQL Browser (UDP 1434) for the
///   instance's port.
///
/// `None` when nothing answered; the caller then keeps the discovered
/// `host\instance` string and lets the driver try.
pub fn resolve_arc_endpoint(
    info: &ArcHostInfo,
    prober: &dyn ReachProber,
    timeout: Duration,
) -> Option<ArcEndpoint> {
    if info.candidates.is_empty() {
        return None;
    }
    let fixed_port = info
        .static_port
        .or_else(|| info.is_default_instance().then_some(DEFAULT_SQL_PORT));
    let results: Vec<Option<u16>> = std::thread::scope(|scope| {
        let handles: Vec<_> = info
            .candidates
            .iter()
            .map(|host| {
                scope.spawn(move || match fixed_port {
                    Some(port) => prober.tcp_open(host, port, timeout).then_some(port),
                    None => prober.browser_port(host, &info.instance_name, timeout),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    info.candidates
        .iter()
        .zip(results)
        .find_map(|(host, port)| {
            port.map(|port| ArcEndpoint {
                host: host.clone(),
                port,
            })
        })
}

/// Extracts the TCP port for `instance` from a SQL Browser `SVR_RESP`
/// (`0x05`, little-endian u16 length, then
/// `ServerName;X;InstanceName;Y;IsClustered;No;Version;16.0;tcp;1433;;` with
/// one `;;`-terminated block per instance).
pub fn parse_browser_response(bytes: &[u8], instance: &str) -> Option<u16> {
    if bytes.len() < 3 || bytes[0] != 0x05 {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes[3..]);
    text.split(";;").find_map(|block| {
        let parts: Vec<&str> = block.split(';').collect();
        let value = |key: &str| {
            parts
                .chunks(2)
                .find(|kv| kv.len() == 2 && kv[0].eq_ignore_ascii_case(key))
                .map(|kv| kv[1])
        };
        let name = value("InstanceName")?;
        if !name.eq_ignore_ascii_case(instance) {
            return None;
        }
        value("tcp")?.trim().parse::<u16>().ok().filter(|p| *p != 0)
    })
}

/// Real sockets. DNS lookups are blocking and only bounded by the OS
/// resolver; they run on the probe threads, in parallel.
pub struct SystemProber;

/// `None` when the name is unknown or offline mode is on.
fn first_addr(host: &str, port: u16) -> Option<SocketAddr> {
    #[cfg(not(target_arch = "wasm32"))]
    if admit(Feature::CloudDiscovery, host) == Verdict::Block {
        return None;
    }
    (host, port).to_socket_addrs().ok()?.next()
}

impl ReachProber for SystemProber {
    fn tcp_open(&self, host: &str, port: u16, timeout: Duration) -> bool {
        first_addr(host, port)
            .is_some_and(|addr| std::net::TcpStream::connect_timeout(&addr, timeout).is_ok())
    }

    fn browser_port(&self, host: &str, instance: &str, timeout: Duration) -> Option<u16> {
        let addr = first_addr(host, SQL_BROWSER_PORT)?;
        let bind = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(bind).ok()?;
        socket.set_read_timeout(Some(timeout)).ok()?;
        // CLNT_UCAST_INST: 0x04, instance name, NUL.
        let mut request = vec![0x04];
        request.extend(instance.bytes().take(32));
        request.push(0);
        socket.send_to(&request, addr).ok()?;
        let mut buf = [0u8; 4096];
        let (len, _) = socket.recv_from(&mut buf).ok()?;
        parse_browser_response(&buf[..len], instance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeProber {
        tcp: Vec<(&'static str, u16)>,
        browser: HashMap<&'static str, u16>,
    }

    impl ReachProber for FakeProber {
        fn tcp_open(&self, host: &str, port: u16, _: Duration) -> bool {
            self.tcp.contains(&(host, port))
        }
        fn browser_port(&self, host: &str, _instance: &str, _: Duration) -> Option<u16> {
            self.browser.get(host).copied()
        }
    }

    fn info(instance: &str, port: Option<u16>) -> ArcHostInfo {
        ArcHostInfo {
            machine_name: "BOX".into(),
            instance_name: instance.into(),
            static_port: port,
            candidates: vec![
                "box.corp.contoso.com".into(),
                "BOX".into(),
                "10.0.0.5".into(),
                "10.0.0.6".into(),
            ],
        }
    }

    #[test]
    fn first_answering_candidate_in_order_wins() {
        let prober = FakeProber {
            tcp: vec![("10.0.0.6", 1433), ("10.0.0.5", 1433)],
            browser: HashMap::new(),
        };
        let ep = resolve_arc_endpoint(&info("MSSQLSERVER", None), &prober, PROBE_TIMEOUT);
        assert_eq!(
            ep,
            Some(ArcEndpoint {
                host: "10.0.0.5".into(),
                port: 1433
            })
        );
    }

    #[test]
    fn static_port_is_probed_for_named_instances() {
        let prober = FakeProber {
            tcp: vec![("BOX", 50001)],
            browser: HashMap::new(),
        };
        let ep = resolve_arc_endpoint(&info("SALES", Some(50001)), &prober, PROBE_TIMEOUT).unwrap();
        assert_eq!((ep.host.as_str(), ep.port), ("BOX", 50001));
    }

    #[test]
    fn named_instance_without_port_asks_sql_browser() {
        let prober = FakeProber {
            tcp: vec![("box.corp.contoso.com", 1433)],
            browser: HashMap::from([("10.0.0.6", 49731)]),
        };
        let ep = resolve_arc_endpoint(&info("SALES", None), &prober, PROBE_TIMEOUT).unwrap();
        assert_eq!((ep.host.as_str(), ep.port), ("10.0.0.6", 49731));
    }

    #[test]
    fn nothing_reachable_or_no_candidates_is_none() {
        let prober = FakeProber {
            tcp: vec![],
            browser: HashMap::new(),
        };
        assert!(resolve_arc_endpoint(&info("MSSQLSERVER", None), &prober, PROBE_TIMEOUT).is_none());
        let mut empty = info("MSSQLSERVER", None);
        empty.candidates.clear();
        assert!(resolve_arc_endpoint(&empty, &prober, PROBE_TIMEOUT).is_none());
    }

    fn svr_resp(text: &str) -> Vec<u8> {
        let mut out = vec![0x05];
        out.extend((text.len() as u16).to_le_bytes());
        out.extend(text.as_bytes());
        out
    }

    #[test]
    fn browser_response_picks_the_named_instance_port() {
        let resp = svr_resp(
            "ServerName;BOX;InstanceName;MSSQLSERVER;IsClustered;No;Version;16.0.1000.6;tcp;1433;;\
             ServerName;BOX;InstanceName;SALES;IsClustered;No;Version;16.0.1000.6;tcp;49731;np;\\\\BOX\\pipe\\MSSQL$SALES\\sql\\query;;",
        );
        assert_eq!(parse_browser_response(&resp, "sales"), Some(49731));
        assert_eq!(parse_browser_response(&resp, "MSSQLSERVER"), Some(1433));
        assert_eq!(parse_browser_response(&resp, "OTHER"), None);
        assert_eq!(parse_browser_response(b"\x04junk", "SALES"), None);
        assert_eq!(
            parse_browser_response(
                &svr_resp("ServerName;BOX;InstanceName;SALES;np;x;;"),
                "SALES"
            ),
            None
        );
    }
}
