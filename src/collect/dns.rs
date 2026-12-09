//! DNS lookup checks against explicitly configured recursive resolvers.
//!
//! One resolver is created per distinct configured server, then every DNS name
//! is looked up against it. Results are returned in deterministic order:
//! server-major, then name (the same order as the input slices). A malformed
//! server string never panics: every name for that server gets a failed
//! [`DnsResult`] carrying the parse error.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use hickory_resolver::config::{
    LookupIpStrategy, NameServerConfigGroup, ResolverConfig, ResolverOpts,
};
use hickory_resolver::TokioAsyncResolver;

use crate::types::DnsResult;

/// Standard DNS port used when the configured server does not include one.
const DEFAULT_DNS_PORT: u16 = 53;
/// Per-request timeout; a dead resolver should not stall a diagnosis run.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Retries after a failed attempt (hickory's own retry count, not extra ones).
const LOOKUP_ATTEMPTS: usize = 2;

/// Resolve every configured name through every distinct configured server.
///
/// Returns exactly `names.len() * distinct_server_count` results in
/// server-major order. Individual failures (bad server string, timeout,
/// NXDOMAIN, ...) are reported in the result rather than aborting the whole
/// collection.
pub async fn collect(names: &[String], servers: &[String]) -> Vec<DnsResult> {
    if names.is_empty() || servers.is_empty() {
        return Vec::new();
    }

    let servers = dedupe_servers(servers);

    let mut lookups = Vec::with_capacity(names.len().saturating_mul(servers.len()));

    for server in &servers {
        // Build the resolver once per server and share it (via cheap clones)
        // across all names, so the connection pool and cache are reused.
        // Parsing is pure and happens before any I/O, so an invalid address
        // becomes data instead of an error that loses the per-name results.
        let resolver = parse_server(server).map(build_resolver);

        for name in names {
            lookups.push(lookup_one(resolver.clone(), server.clone(), name.clone()));
        }
    }

    join_all(lookups).await
}

/// Trim each configured server and drop case-insensitive duplicates, keeping
/// the first spelling of each. Deduplicating before building resolvers means a
/// server listed twice cannot produce duplicate lookups or duplicate rows.
fn dedupe_servers(servers: &[String]) -> Vec<String> {
    let mut distinct: Vec<String> = Vec::with_capacity(servers.len());

    for raw in servers {
        let server = raw.trim();
        if distinct
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(server))
        {
            continue;
        }
        distinct.push(server.to_string());
    }

    distinct
}

/// Perform one timed lookup. `resolver` is either a ready resolver for the
/// server or the reason the server string could not be used.
async fn lookup_one(
    resolver: Result<TokioAsyncResolver, String>,
    server: String,
    name: String,
) -> DnsResult {
    let started = Instant::now();

    let resolver = match resolver {
        Ok(resolver) => resolver,
        Err(error) => return failure(server, name, started.elapsed(), error),
    };

    let query = name.trim();
    if query.is_empty() {
        return failure(
            server,
            name,
            started.elapsed(),
            "empty DNS name".to_string(),
        );
    }

    match resolver.lookup_ip(query).await {
        Ok(lookup) => {
            let resolved: Vec<String> = lookup.iter().map(|ip| ip.to_string()).collect();
            if resolved.is_empty() {
                failure(
                    server,
                    name,
                    started.elapsed(),
                    "no addresses returned".to_string(),
                )
            } else {
                DnsResult {
                    server,
                    name,
                    resolved,
                    elapsed: started.elapsed(),
                    ok: true,
                    error: None,
                }
            }
        }
        Err(error) => failure(server, name, started.elapsed(), error.to_string()),
    }
}

/// Build a failed result; keeps the input labels so the UI can attribute it.
fn failure(server: String, name: String, elapsed: Duration, error: String) -> DnsResult {
    DnsResult {
        server,
        name,
        resolved: Vec::new(),
        elapsed,
        ok: false,
        error: Some(error),
    }
}

/// Parse a configured server into a socket address.
///
/// Accepts a bare IPv4/IPv6 address (port defaults to 53) or the explicit
/// forms `IPv4:port` and `[IPv6]:port`. An IPv6 port is only honoured in the
/// bracketed form, so a bare IPv6 string is always read as one address (with
/// the default port) and never silently split at its last colon. Hostnames are
/// deliberately not resolved here: the server list is expected to be literal
/// addresses, and a bad entry must surface as an error on each affected result
/// rather than a panic.
fn parse_server(raw: &str) -> Result<SocketAddr, String> {
    let server = raw.trim();
    if server.is_empty() {
        return Err("invalid DNS server: empty value".to_string());
    }

    // Brackets are the only way to give an IPv6 address an explicit port.
    if server.starts_with('[') {
        let addr = server
            .parse::<SocketAddr>()
            .map_err(|_| format!("invalid DNS server '{raw}': expected [IPv6]:port"))?;
        if addr.port() == 0 {
            return Err(format!("invalid DNS server '{raw}': port must be non-zero"));
        }
        return Ok(addr);
    }

    if let Ok(ip) = server.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_DNS_PORT));
    }

    // Only IPv4 may carry an unbracketed explicit port.
    if let Ok(SocketAddr::V4(addr)) = server.parse::<SocketAddr>() {
        if addr.port() == 0 {
            return Err(format!("invalid DNS server '{raw}': port must be non-zero"));
        }
        return Ok(SocketAddr::V4(addr));
    }

    Err(format!(
        "invalid DNS server '{raw}': expected an IPv4 address, an IPv6 address, IPv4:port, or [IPv6]:port"
    ))
}

/// Create a resolver that talks only to `addr`.
fn build_resolver(addr: SocketAddr) -> TokioAsyncResolver {
    // from_ips_clear registers both UDP and TCP transports on the given port,
    // matching how a recursive resolver is normally probed.
    let name_servers = NameServerConfigGroup::from_ips_clear(&[addr.ip()], addr.port(), true);
    let config = ResolverConfig::from_parts(None, Vec::new(), name_servers);

    let mut options = ResolverOpts::default();
    options.timeout = LOOKUP_TIMEOUT;
    options.attempts = LOOKUP_ATTEMPTS;
    // Fetch A and AAAA in parallel so the result lists every resolved address.
    options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    // Diagnose the configured upstream, not whatever the OS hosts file says.
    options.use_hosts_file = false;

    TokioAsyncResolver::tokio(config, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_server_defaults_ipv4_to_port_53() {
        let addr = parse_server("1.1.1.1").expect("plain IPv4 server must parse");
        assert_eq!(
            addr,
            SocketAddr::new("1.1.1.1".parse::<IpAddr>().unwrap(), DEFAULT_DNS_PORT)
        );
    }

    #[test]
    fn parse_server_defaults_ipv6_to_port_53() {
        let addr = parse_server("2606:4700:4700::1111").expect("plain IPv6 server must parse");
        assert!(addr.ip().is_ipv6());
        assert_eq!(addr.port(), DEFAULT_DNS_PORT);
    }

    #[test]
    fn parse_server_honors_explicit_port() {
        let v4 = parse_server("8.8.8.8:5353").expect("IPv4:port must parse");
        assert_eq!(
            v4,
            SocketAddr::new("8.8.8.8".parse::<IpAddr>().unwrap(), 5353)
        );

        let v6 = parse_server("[::1]:5353").expect("[IPv6]:port must parse");
        assert_eq!(v6.port(), 5353);
        assert!(v6.ip().is_ipv6());
    }

    #[test]
    fn parse_server_keeps_bare_ipv6_as_one_host() {
        // The trailing `:53` is the last hextet of the address, not a port.
        let addr = parse_server("2001:db8::1:53").expect("bare IPv6 server must parse");
        assert_eq!(
            addr.ip(),
            "2001:db8::1:53".parse::<IpAddr>().unwrap(),
            "bare IPv6 must not be split into host and port"
        );
        assert_eq!(addr.port(), DEFAULT_DNS_PORT);

        // An IPv6 port is honoured only in the bracketed form.
        let bracketed = parse_server("[2001:db8::1]:5353").expect("[IPv6]:port must parse");
        assert_eq!(bracketed.port(), 5353);
        assert_eq!(bracketed.ip(), "2001:db8::1".parse::<IpAddr>().unwrap());

        assert!(
            parse_server("2001:db8::1:port").is_err(),
            "an unbracketed IPv6 with a non-hextet suffix must be rejected"
        );
    }

    #[test]
    fn parse_server_trims_surrounding_whitespace() {
        let addr = parse_server("  1.1.1.1  ").expect("padded server must parse");
        assert_eq!(addr.port(), DEFAULT_DNS_PORT);
        assert_eq!(addr.ip(), "1.1.1.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn parse_server_rejects_malformed_values_without_panicking() {
        let malformed = [
            "",
            "   ",
            "not-a-host",
            "1.1.1.1:notaport",
            "1.1.1.1:0",
            "999.1.1.1",
            "1.1.1.1:65536",
            "[::1",
        ];

        for raw in malformed {
            let error = parse_server(raw).expect_err("malformed server must be rejected");
            assert!(!error.is_empty(), "error text must explain the failure");
        }
    }

    #[test]
    fn failure_result_carries_labels_and_error() {
        let result = failure(
            "bad server".to_string(),
            "cloudflare.com".to_string(),
            Duration::from_millis(2),
            "boom".to_string(),
        );

        assert!(!result.ok);
        assert_eq!(result.server, "bad server");
        assert_eq!(result.name, "cloudflare.com");
        assert!(result.resolved.is_empty());
        assert_eq!(result.error.as_deref(), Some("boom"));
        assert_eq!(result.elapsed, Duration::from_millis(2));
    }

    // Invalid servers fail before any resolver or socket is created, so these
    // tests exercise ordering and error propagation without touching the network.
    #[tokio::test]
    async fn collect_returns_server_major_order_and_exact_count() {
        let names = vec!["a.example".to_string(), "b.example".to_string()];
        let servers = vec!["bad-one".to_string(), "bad-two".to_string()];

        let results = collect(&names, &servers).await;

        assert_eq!(results.len(), names.len() * servers.len());
        let order: Vec<(&str, &str)> = results
            .iter()
            .map(|result| (result.server.as_str(), result.name.as_str()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("bad-one", "a.example"),
                ("bad-one", "b.example"),
                ("bad-two", "a.example"),
                ("bad-two", "b.example"),
            ]
        );
        assert!(results.iter().all(|result| !result.ok));
        assert!(results.iter().all(|result| {
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("invalid DNS server"))
        }));
    }

    #[tokio::test]
    async fn collect_dedupes_servers_case_insensitively() {
        let names = vec!["a.example".to_string()];
        let servers = vec![
            "bad-one".to_string(),
            "  BAD-one ".to_string(),
            "bad-one".to_string(),
            "bad-two".to_string(),
            "Bad-Two".to_string(),
        ];

        let results = collect(&names, &servers).await;

        assert_eq!(results.len(), 2, "one row per distinct server and name");
        assert_eq!(results[0].server, "bad-one");
        assert_eq!(results[1].server, "bad-two");
        assert!(results.iter().all(|result| !result.ok));
    }

    #[tokio::test]
    async fn collect_reports_parse_error_for_every_name() {
        let names = vec!["cloudflare.com".to_string(), "google.com".to_string()];
        let servers = vec!["not-an-ip".to_string()];

        let results = collect(&names, &servers).await;

        assert_eq!(results.len(), 2);
        for (result, name) in results.iter().zip(names.iter()) {
            assert_eq!(result.server, "not-an-ip");
            assert_eq!(&result.name, name);
            assert!(!result.ok);
            assert!(result.resolved.is_empty());
            assert!(result.error.is_some());
        }
    }
}
