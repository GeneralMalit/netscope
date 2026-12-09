//! Live sampling helpers for the continuous dashboard.
//!
//! The LIVE view needs one cheap observation per tick rather than a full
//! snapshot: a single ping per target and the cumulative OS byte counters.
//! Failures surface as `None` so the UI can render a missed sample instead of
//! an error.

#[cfg(windows)]
use tokio::process::Command;

use crate::collect::ping;

/// Send one ping to `target` and return the round-trip time in milliseconds.
///
/// Reuses the snapshot ping collector with a count of one, so a timeout, an
/// unreachable host, or a missing `ping` binary all come back as `None`
/// instead of an error or a panic.
pub async fn ping_once(target: &str) -> Option<f64> {
    let results = ping::collect(&[target.to_string()], 1).await;
    results.into_iter().next().and_then(|result| result.min_ms)
}

/// Read the cumulative byte counters from `netstat -e`.
///
/// Returns `(received_bytes, sent_bytes)` since boot, or `None` when
/// `netstat` cannot be run or its output is not recognized.
#[cfg(windows)]
pub async fn traffic_totals() -> Option<(u64, u64)> {
    let output = Command::new("netstat").arg("-e").output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_netstat_e(&text)
}

/// Always `None`: only Windows exposes the counters through `netstat -e`.
#[cfg(not(windows))]
pub async fn traffic_totals() -> Option<(u64, u64)> {
    None
}

/// Parse the `Bytes` row of Windows `netstat -e` output.
///
/// The interface statistics table carries lifetime totals in its first data
/// row, e.g.:
///
/// ```text
/// Interface Statistics
///
///                            Received            Sent
///
/// Bytes                     987654321        123456789
/// ```
///
/// Fields are whitespace separated, so extra spaces, tabs, and trailing `\r`
/// are tolerated. Returns `(received, sent)` in bytes, or `None` when the
/// `Bytes` row is missing or its two counters are not valid `u64`s.
pub fn parse_netstat_e(text: &str) -> Option<(u64, u64)> {
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(label) = fields.next() else {
            continue;
        };
        if !label.eq_ignore_ascii_case("Bytes") {
            continue;
        }
        let received = fields.next()?.parse().ok()?;
        let sent = fields.next()?.parse().ok()?;
        return Some((received, sent));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real-world `netstat -e` shape: header block, right-aligned counters,
    /// CRLF line endings, and a blank line before the table.
    const NETSTAT_FIXTURE: &str = "Interface Statistics\r\n\r\n\
                           Received            Sent\r\n\r\n\
Bytes                    987654321        123456789\r\n\
Unicast packets              123456              78901\r\n\
Non-unicast packets            3456               7890\r\n\
Discards                        0                  0\r\n\
Errors                          0                  0\r\n\
Unknown protocols               0\r\n";

    #[test]
    fn parses_realistic_netstat_output() {
        assert_eq!(
            parse_netstat_e(NETSTAT_FIXTURE),
            Some((987_654_321, 123_456_789))
        );
    }

    #[test]
    fn parses_tabs_extra_spaces_and_carriage_returns() {
        let text = "\tBytes\t\t42\t7\r\n";
        assert_eq!(parse_netstat_e(text), Some((42, 7)));

        let text = "   Bytes        1000          2000   \n";
        assert_eq!(parse_netstat_e(text), Some((1000, 2000)));
    }

    #[test]
    fn ignores_bytes_not_at_start_of_line() {
        let text = "Total Bytes 1 2\nBytes 3 4\n";
        assert_eq!(parse_netstat_e(text), Some((3, 4)));
    }

    #[test]
    fn returns_none_without_bytes_row() {
        assert_eq!(parse_netstat_e(""), None);
        assert_eq!(
            parse_netstat_e("Interface Statistics\n\nReceived  Sent\n"),
            None
        );
    }

    #[test]
    fn returns_none_for_malformed_bytes_row() {
        assert_eq!(parse_netstat_e("Bytes\n"), None);
        assert_eq!(parse_netstat_e("Bytes 12\n"), None);
        assert_eq!(parse_netstat_e("Bytes oops 7\n"), None);
        assert_eq!(parse_netstat_e("Bytes 12 nope\n"), None);
    }
}
