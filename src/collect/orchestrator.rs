//! Concurrent snapshot orchestration.
//!
//! Every collector is started at the same time under its own deadline and its
//! outcome is folded into a single [`Snapshot`]. Collectors signal failure
//! through `anyhow::Result`; those failures, including timeouts, are recorded
//! in `Snapshot::errors` rather than propagated, so a snapshot is always
//! produced even when every network check fails.

use std::time::Duration;

use crate::collect::{dns, interface, ping, throughput, trace, wifi};
use crate::config::Config;
use crate::types::{DnsResult, Snapshot};

/// Per-collector deadlines; a hung command or dead resolver must not stall a
/// refresh forever.
const INTERFACE_TIMEOUT: Duration = Duration::from_secs(10);
const WIFI_TIMEOUT: Duration = Duration::from_secs(10);
const DNS_TIMEOUT: Duration = Duration::from_secs(20);
const PING_TIMEOUT: Duration = Duration::from_secs(25);
const TRACE_TIMEOUT: Duration = Duration::from_secs(70);
const THROUGHPUT_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn gather(config: &Config) -> Snapshot {
    // Capture the timestamp before awaiting anything so it marks the start of
    // the collection rather than the end of the slowest check.
    let generated_at = local_timestamp();

    let throughput_future = async {
        if config.throughput_enabled {
            Some(throughput::collect(&config.throughput_url).await)
        } else {
            None
        }
    };

    let (interfaces, wifi_info, dns_results, ping_results, trace_result, throughput_result) = tokio::join!(
        tokio::time::timeout(INTERFACE_TIMEOUT, interface::collect()),
        tokio::time::timeout(WIFI_TIMEOUT, wifi::collect()),
        tokio::time::timeout(
            DNS_TIMEOUT,
            dns::collect(&config.dns_names, &config.dns_servers)
        ),
        tokio::time::timeout(
            PING_TIMEOUT,
            ping::collect(&config.ping_targets, config.ping_count)
        ),
        tokio::time::timeout(
            TRACE_TIMEOUT,
            trace::collect(&config.trace_target, config.max_hops)
        ),
        tokio::time::timeout(THROUGHPUT_TIMEOUT, throughput_future),
    );

    let mut snapshot = Snapshot {
        generated_at,
        ..Snapshot::default()
    };
    let mut errors = Vec::new();

    match interfaces {
        Ok(Ok(found)) => snapshot.interfaces = found,
        Ok(Err(error)) => errors.push(format!("interfaces: {error:#}")),
        Err(_) => errors.push(timeout_error("interfaces", INTERFACE_TIMEOUT)),
    }

    match wifi_info {
        Ok(Ok(info)) => snapshot.wifi = info,
        Ok(Err(error)) => errors.push(format!("wifi: {error:#}")),
        Err(_) => errors.push(timeout_error("wifi", WIFI_TIMEOUT)),
    }

    match dns_results {
        Ok(results) => {
            // Group failures per server: one unreachable resolver becomes one
            // line listing every name that failed through it.
            errors.extend(dns_error_lines(&results));
            snapshot.dns = results;
        }
        Err(_) => errors.push(timeout_error("dns", DNS_TIMEOUT)),
    }

    match ping_results {
        Ok(results) => {
            for result in &results {
                if !result.ok {
                    errors.push(format!(
                        "ping {}: {}",
                        result.target,
                        result.error.as_deref().unwrap_or("no reply")
                    ));
                }
            }
            snapshot.pings = results;
        }
        Err(_) => errors.push(timeout_error("ping", PING_TIMEOUT)),
    }

    match trace_result {
        Ok(Ok(hops)) => snapshot.traces.push((config.trace_target.clone(), hops)),
        // The collector's own error already names the target.
        Ok(Err(error)) => errors.push(format!("traceroute: {error:#}")),
        Err(_) => errors.push(timeout_error("traceroute", TRACE_TIMEOUT)),
    }

    match throughput_result {
        Ok(Some(Ok(result))) => {
            if !result.ok {
                errors.push(format!(
                    "throughput {}: {}",
                    result.url,
                    result.error.as_deref().unwrap_or("transfer failed")
                ));
            }
            snapshot.throughput = Some(result);
        }
        Ok(Some(Err(error))) => {
            errors.push(format!("throughput {}: {error:#}", config.throughput_url));
        }
        Ok(None) => {}
        Err(_) => errors.push(timeout_error("throughput", THROUGHPUT_TIMEOUT)),
    }

    snapshot.errors = errors;
    snapshot
}

/// Timeout line for `section`; the section stays empty in the snapshot.
fn timeout_error(section: &str, limit: Duration) -> String {
    format!("{section}: timed out after {}s", limit.as_secs())
}

/// One error line per server with failed lookups, naming every affected name
/// and the first error seen for that server.
fn dns_error_lines(results: &[DnsResult]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut reported_servers: Vec<&str> = Vec::new();

    for failed in results.iter().filter(|result| !result.ok) {
        if reported_servers.contains(&failed.server.as_str()) {
            continue;
        }
        reported_servers.push(failed.server.as_str());

        let mut names = Vec::new();
        let mut first_error: Option<&str> = None;
        for result in results
            .iter()
            .filter(|result| !result.ok && result.server == failed.server)
        {
            names.push(result.name.as_str());
            if first_error.is_none() {
                first_error = result.error.as_deref();
            }
        }

        lines.push(format!(
            "dns server {}: failed for {} ({})",
            failed.server,
            names.join(", "),
            first_error.unwrap_or("lookup failed")
        ));
    }

    lines
}

/// Snapshot timestamp as `YYYY-MM-DD HH:MM:SS` with an explicit zone suffix.
///
/// `std` only exposes UTC (`SystemTime`), so the Windows build asks the OS for
/// local time directly; this keeps the dependency list unchanged. If that call
/// yields no date, the timestamp falls back to UTC rather than a zero year.
#[cfg(windows)]
fn local_timestamp() -> String {
    let mut time = WinSystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };

    // SAFETY: `get_local_time` is the Win32 `GetLocalTime` binding and writes a
    // SYSTEMTIME into the valid, correctly laid out pointer we pass.
    unsafe { get_local_time(&mut time) };

    if time.year == 0 {
        // `GetLocalTime` left the struct zeroed; report an explicit UTC stamp
        // instead of a nonsense year.
        return utc_timestamp();
    }

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} local",
        time.year, time.month, time.day, time.hour, time.minute, time.second
    )
}

#[cfg(windows)]
#[allow(dead_code)] // `day_of_week`/`milliseconds` exist only to match SYSTEMTIME.
#[repr(C)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    #[link_name = "GetLocalTime"]
    fn get_local_time(time: *mut WinSystemTime);
}

/// UTC timestamp, used on non-Windows targets and as the Windows fallback.
fn utc_timestamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);

    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60
    )
}

#[cfg(not(windows))]
fn local_timestamp() -> String {
    utc_timestamp()
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    // Howard Hinnant's days-from-civil inverse, epoch 1970-01-01.
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let month = month as u32;

    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_timestamp_is_zone_labeled_and_well_formed() {
        let stamp = utc_timestamp();
        assert!(stamp.ends_with(" UTC"), "unexpected timestamp: {stamp}");
        assert_eq!(stamp.len(), 23, "unexpected timestamp: {stamp}");
    }

    #[test]
    fn civil_from_days_starts_at_the_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn dns_failures_are_grouped_once_per_server() {
        let failed = |server: &str, name: &str, error: &str| DnsResult {
            server: server.to_string(),
            name: name.to_string(),
            resolved: Vec::new(),
            elapsed: Duration::from_millis(1),
            ok: false,
            error: Some(error.to_string()),
        };
        let resolved = |server: &str, name: &str| DnsResult {
            server: server.to_string(),
            name: name.to_string(),
            resolved: vec!["203.0.113.1".to_string()],
            elapsed: Duration::from_millis(1),
            ok: true,
            error: None,
        };

        let results = vec![
            failed("1.1.1.1", "a.example", "timeout"),
            failed("1.1.1.1", "b.example", "servfail"),
            resolved("1.1.1.1", "c.example"),
            failed("8.8.8.8", "a.example", "refused"),
        ];

        assert_eq!(
            dns_error_lines(&results),
            vec![
                "dns server 1.1.1.1: failed for a.example, b.example (timeout)".to_string(),
                "dns server 8.8.8.8: failed for a.example (refused)".to_string(),
            ]
        );
    }

    #[test]
    fn timeout_errors_name_the_section_and_limit() {
        assert_eq!(
            timeout_error("interfaces", INTERFACE_TIMEOUT),
            "interfaces: timed out after 10s"
        );
        assert_eq!(
            timeout_error("wifi", WIFI_TIMEOUT),
            "wifi: timed out after 10s"
        );
        assert_eq!(
            timeout_error("dns", DNS_TIMEOUT),
            "dns: timed out after 20s"
        );
        assert_eq!(
            timeout_error("ping", PING_TIMEOUT),
            "ping: timed out after 25s"
        );
        assert_eq!(
            timeout_error("traceroute", TRACE_TIMEOUT),
            "traceroute: timed out after 70s"
        );
        assert_eq!(
            timeout_error("throughput", THROUGHPUT_TIMEOUT),
            "throughput: timed out after 30s"
        );
    }
}
