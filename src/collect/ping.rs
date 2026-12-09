use std::net::IpAddr;

use futures_util::future::join_all;
use tokio::process::Command;

use crate::types::PingResult;

/// Run `ping` for every target concurrently.
///
/// One result is returned per target, in input order. Failures (including a
/// missing `ping` binary) are reported through `PingResult::error` and never
/// abort the batch.
pub async fn collect(targets: &[String], count: u32) -> Vec<PingResult> {
    let count = count.max(1);
    let runs = targets.iter().cloned().map(|target| run_one(target, count));
    join_all(runs).await
}

async fn run_one(target: String, count: u32) -> PingResult {
    let mut command = Command::new("ping");
    if cfg!(windows) {
        command
            .arg("-n")
            .arg(count.to_string())
            .arg("-w")
            .arg("1000");
    } else {
        command.arg("-c").arg(count.to_string()).arg("-W").arg("1");
    }
    command.arg(&target);

    match command.output().await {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            if stdout.trim().is_empty() {
                let error = first_line(&stderr).unwrap_or_else(|| match output.status.code() {
                    Some(code) => format!("ping produced no output (exit status {code})"),
                    None => "ping produced no output".to_string(),
                });
                return failed(target, error);
            }

            let mut result = parse_ping(&stdout, &target);
            if !result.ok && result.error.as_deref() == Some("no ping statistics found") {
                if let Some(line) = first_line(&stderr) {
                    result.error = Some(line);
                }
            }
            result
        }
        Err(err) => failed(target, format!("failed to run ping: {err}")),
    }
}

fn failed(target: String, error: String) -> PingResult {
    let resolved_ip = target.parse::<IpAddr>().ok().map(|ip| ip.to_string());
    PingResult {
        target,
        resolved_ip,
        // The process never produced a measurement, so no loss was observed:
        // this stays distinct from a run that sent packets and lost them all.
        sent: 0,
        received: 0,
        loss_percent: 0.0,
        min_ms: None,
        avg_ms: None,
        max_ms: None,
        jitter_ms: None,
        ok: false,
        error: Some(error),
    }
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Parse one `ping` invocation's output into a [`PingResult`].
///
/// Handles the English Windows format (`Reply from ... time=12ms`, `Packets:
/// Sent = ...`) and the Linux/macOS format (`... time=12.3 ms`, `N packets
/// transmitted, ...`, `rtt min/avg/max/mdev = ...`). Per-reply times are used
/// for min/avg/max and population standard deviation (jitter); the printed
/// summary is a fallback so partial or summary-only output still yields data.
/// Missing or malformed sections degrade to defaults instead of panicking.
pub fn parse_ping(text: &str, target: &str) -> PingResult {
    let mut samples: Vec<f64> = Vec::new();
    let mut timeouts: u32 = 0;
    let mut sent = None;
    let mut received = None;
    let mut lost = None;
    let mut min_ms = None;
    let mut avg_ms = None;
    let mut max_ms = None;
    let mut mdev_ms = None;

    for line in text.lines() {
        let low = line.to_ascii_lowercase();

        if let Some(sample) = extract_time_ms(&low) {
            samples.push(sample);
        } else if is_timeout_line(&low) {
            timeouts += 1;
        }

        // Windows summary:
        // Packets: Sent = 4, Received = 4, Lost = 0 (0% loss),
        if low.contains("packets") && low.contains("sent") && low.contains("received") {
            if let Some(value) = number_after(&low, "sent") {
                sent = Some(value.round() as u32);
            }
            if let Some(value) = number_after(&low, "received") {
                received = Some(value.round() as u32);
            }
            if let Some(value) = number_after(&low, "lost") {
                lost = Some(value.round() as u32);
            }
        }

        // Linux/macOS summary:
        // 4 packets transmitted, 4 received, 0% packet loss
        if low.contains("packets transmitted") {
            if let Some(value) = trailing_number_before(&low, "packets transmitted") {
                sent = Some(value.round() as u32);
            }
            if let Some(value) = trailing_number_before(&low, "received") {
                received = Some(value.round() as u32);
            }
        }

        // Windows RTT summary: Minimum = 9ms, Maximum = 12ms, Average = 10ms
        if low.contains("minimum") && low.contains("maximum") {
            if let Some(value) = number_after(&low, "minimum") {
                min_ms = Some(value);
            }
            if let Some(value) = number_after(&low, "maximum") {
                max_ms = Some(value);
            }
            if let Some(value) = number_after(&low, "average") {
                avg_ms = Some(value);
            }
        }

        // Linux/macOS RTT summary:
        // rtt min/avg/max/mdev = 10.200/12.200/14.100/1.600 ms
        if low.contains("min/avg/max") {
            if let Some((min, avg, max, mdev)) = parse_rtt_summary(&low) {
                min_ms = Some(min);
                avg_ms = Some(avg);
                max_ms = Some(max);
                if let Some(mdev) = mdev {
                    mdev_ms = Some(mdev);
                }
            }
        }
    }

    let explicit_loss = parse_loss_percent(&text.to_ascii_lowercase());

    // Localized summaries do not match the English keywords above. Derive the
    // counts from the per-request lines instead: every timed reply is one
    // received packet, and every timeout/rejection line is one lost attempt.
    // Counting the replies alone would turn partial loss into 0% loss.
    if sent.is_none() && received.is_none() && lost.is_none() {
        let replies = samples.len() as u32;
        if replies > 0 || timeouts > 0 {
            received = Some(replies);
            sent = Some(replies + timeouts);
        }
    }

    // Counts can be missing when only a partial summary was captured.
    if received.is_none() {
        received = match (sent, lost) {
            (Some(sent), Some(lost)) => Some(sent.saturating_sub(lost)),
            _ => None,
        };
    }
    if sent.is_none() {
        sent = match (received, lost) {
            (Some(received), Some(lost)) => Some(received.saturating_add(lost)),
            _ => received,
        };
    }
    if received.is_none() {
        if let (Some(sent), Some(percent)) = (sent, explicit_loss) {
            received = Some((sent as f64 * (1.0 - percent / 100.0)).round() as u32);
        }
    }
    // A summary that names `Sent` but not `Received` leaves the observed
    // replies as the best lower bound. Never derive `sent` from the replies:
    // that would report truncated or localized runs with losses as 0% loss.
    if received.is_none() && sent.is_some() && !samples.is_empty() {
        received = Some(samples.len() as u32);
    }

    let sent = sent.unwrap_or(0);
    let received = received.unwrap_or(0);
    let received = if sent > 0 {
        received.min(sent)
    } else {
        received
    };

    let loss_percent = explicit_loss
        .or_else(|| match (lost, sent) {
            (Some(lost), sent) if sent > 0 => Some(lost as f64 * 100.0 / sent as f64),
            _ => None,
        })
        .unwrap_or_else(|| {
            if sent > 0 {
                (sent.saturating_sub(received)) as f64 * 100.0 / sent as f64
            } else if samples.is_empty() && timeouts == 0 {
                100.0
            } else {
                0.0
            }
        })
        .clamp(0.0, 100.0);

    let (min_ms, avg_ms, max_ms, jitter_ms) = if samples.is_empty() {
        (min_ms, avg_ms, max_ms, mdev_ms)
    } else {
        let sample_count = samples.len() as f64;
        let avg = samples.iter().copied().sum::<f64>() / sample_count;
        let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
        let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        // Population standard deviation over the observed replies.
        let variance = samples
            .iter()
            .map(|sample| {
                let delta = sample - avg;
                delta * delta
            })
            .sum::<f64>()
            / sample_count;
        (Some(min), Some(avg), Some(max), Some(variance.sqrt()))
    };

    let resolved_ip = extract_header_ip(text)
        .or_else(|| target.parse::<IpAddr>().ok().map(|ip| ip.to_string()))
        .or_else(|| extract_reply_ip(text));

    let ok = received > 0;
    let error = if ok {
        None
    } else {
        Some(failure_reason(&text.to_ascii_lowercase(), sent, text))
    };

    PingResult {
        target: target.to_string(),
        resolved_ip,
        sent,
        received,
        loss_percent,
        min_ms,
        avg_ms,
        max_ms,
        jitter_ms,
        ok,
        error,
    }
}

/// Extract a `time=12ms` / `time=12.3 ms` / `time<1ms` sample from an
/// already-lowercased line. Localized Windows builds use `时间=`.
///
/// The `<` form only provides an upper bound; half of it is the documented
/// estimate, so `<1 ms` contributes `0.5` to the statistics.
fn extract_time_ms(low_line: &str) -> Option<f64> {
    for marker in ["time<", "时间<"] {
        if let Some(idx) = low_line.find(marker) {
            let bound = parse_leading_number(&low_line[idx + marker.len()..])?;
            return Some(bound / 2.0);
        }
    }
    for marker in ["time=", "时间="] {
        if let Some(idx) = low_line.find(marker) {
            return parse_leading_number(&low_line[idx + marker.len()..]);
        }
    }
    None
}

/// Detect a probe that produced no echo reply. Windows prints one such line
/// per attempt (`Request timed out.`, `Destination host unreachable.`,
/// `请求超时。`); none of them carries a per-reply time.
fn is_timeout_line(low_line: &str) -> bool {
    const UNREACHABLE: [&str; 5] = [
        "host unreachable",
        "net unreachable",
        "destination unreachable",
        "network is unreachable",
        "port unreachable",
    ];
    low_line.contains("timed out")
        || low_line.contains("超时")
        || UNREACHABLE.iter().any(|marker| low_line.contains(marker))
}

fn parse_rtt_summary(low_line: &str) -> Option<(f64, f64, f64, Option<f64>)> {
    let eq = low_line.find('=')?;
    let rest = low_line[eq + 1..].trim();
    let mut parts = rest.split('/');
    let min = parse_leading_number(parts.next()?.trim())?;
    let avg = parse_leading_number(parts.next()?.trim())?;
    let max = parse_leading_number(parts.next()?.trim())?;
    let mdev = parts
        .next()
        .and_then(|value| parse_leading_number(value.trim()));
    Some((min, avg, max, mdev))
}

fn parse_loss_percent(low_text: &str) -> Option<f64> {
    for marker in ["% packet loss", "% loss"] {
        if let Some(idx) = low_text.find(marker) {
            if let Some(value) = trailing_number(&low_text[..idx]) {
                return Some(value);
            }
        }
    }
    None
}

/// Parse the first number starting after `needle`.
fn number_after(haystack: &str, needle: &str) -> Option<f64> {
    let idx = haystack.find(needle)? + needle.len();
    let rest = &haystack[idx..];
    let start = rest.find(|ch: char| ch.is_ascii_digit())?;
    parse_leading_number(&rest[start..])
}

/// Parse the number immediately before `marker` (ignoring trailing spaces).
fn trailing_number_before(haystack: &str, marker: &str) -> Option<f64> {
    let idx = haystack.find(marker)?;
    trailing_number(&haystack[..idx])
}

/// Parse a leading non-negative decimal number (`.` or `,` separator).
fn parse_leading_number(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let mut end = 0;
    let mut seen_separator = false;
    for (idx, ch) in text.char_indices() {
        match ch {
            '0'..='9' => end = idx + ch.len_utf8(),
            '.' | ',' if !seen_separator => {
                seen_separator = true;
                end = idx + ch.len_utf8();
            }
            _ => break,
        }
    }
    if end == 0 {
        return None;
    }
    let raw = text[..end].replace(',', ".");
    raw.trim_end_matches(['.', ',']).parse::<f64>().ok()
}

/// Parse a trailing non-negative decimal number (`.` or `,` separator).
fn trailing_number(text: &str) -> Option<f64> {
    let text = text.trim_end();
    let mut start = text.len();
    let mut seen_separator = false;
    for (idx, ch) in text.char_indices().rev() {
        match ch {
            '0'..='9' => start = idx,
            '.' | ',' if !seen_separator => {
                seen_separator = true;
                start = idx;
            }
            _ => break,
        }
    }
    if start == text.len() {
        return None;
    }
    let raw = text[start..].replace(',', ".");
    raw.trim_end_matches(['.', ',']).parse::<f64>().ok()
}

/// Windows: `Pinging host [ip] with ...`; Linux: `PING host (ip) ...`.
fn extract_header_ip(text: &str) -> Option<String> {
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        let trimmed = low.trim_start();
        if trimmed.starts_with("pinging ") || trimmed.starts_with("ping ") {
            if let Some(ip) = bracketed_ip(line) {
                return Some(ip);
            }
        }
    }
    None
}

fn bracketed_ip(line: &str) -> Option<String> {
    for (open, close) in [('[', ']'), ('(', ')')] {
        if let Some(start) = line.find(open) {
            if let Some(relative_end) = line[start + 1..].find(close) {
                let token = &line[start + 1..start + 1 + relative_end];
                if let Some(ip) = valid_ip(token) {
                    return Some(ip);
                }
            }
        }
    }
    None
}

/// Extract the IP from `Reply from <ip>:` or Linux's `<n> bytes from <ip>:`.
fn extract_reply_ip(text: &str) -> Option<String> {
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        // `Reply from <router>: Destination host unreachable.` reports the
        // router that failed to forward, not a reply from the target.
        if low.contains("unreachable") {
            continue;
        }
        let rest = if let Some(idx) = low.find("reply from ") {
            &line[idx + "reply from ".len()..]
        } else if let Some(idx) = low.find(" bytes from ") {
            &line[idx + " bytes from ".len()..]
        } else {
            continue;
        };
        if let Some(token) = rest.split_whitespace().next() {
            if let Some(ip) = valid_ip(token) {
                return Some(ip);
            }
        }
    }
    None
}

fn valid_ip(token: &str) -> Option<String> {
    let cleaned = token
        .trim()
        .trim_matches(|ch: char| matches!(ch, '[' | ']' | '(' | ')' | ',' | ';'));
    if let Ok(ip) = cleaned.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    // Windows terminates the address with ':' before the reply details, and
    // IPv6 link-local addresses may carry a scope suffix.
    let trimmed = cleaned
        .split('%')
        .next()
        .unwrap_or(cleaned)
        .trim_end_matches(':');
    trimmed.parse::<IpAddr>().ok().map(|ip| ip.to_string())
}

fn failure_reason(low_text: &str, sent: u32, text: &str) -> String {
    if low_text.contains("could not find host")
        || low_text.contains("unknown host")
        || low_text.contains("name or service not known")
        || low_text.contains("nodename nor servname")
        || low_text.contains("temporary failure in name resolution")
        || low_text.contains("cannot resolve")
    {
        "host not found".to_string()
    } else if low_text.contains("destination host unreachable")
        || low_text.contains("destination net unreachable")
        || low_text.contains("destination unreachable")
        || low_text.contains("port unreachable")
    {
        "destination unreachable".to_string()
    } else if low_text.contains("request timed out") {
        "request timed out (100% packet loss)".to_string()
    } else if low_text.contains("100% packet loss") || low_text.contains("100% loss") {
        "100% packet loss".to_string()
    } else if sent > 0 {
        format!("no replies received ({sent} sent)")
    } else if text.trim().is_empty() {
        "no ping output".to_string()
    } else {
        "no ping statistics found".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(left: f64, right: f64) -> bool {
        (left - right).abs() < 1e-9
    }

    #[test]
    fn parses_windows_replies_and_computes_jitter() {
        let text = r#"Pinging cloudflare.com [104.16.132.229] with 32 bytes of data:
Reply from 104.16.132.229: bytes=32 time=12ms TTL=57
Reply from 104.16.132.229: bytes=32 time=10ms TTL=57
Reply from 104.16.132.229: bytes=32 time=9ms TTL=57
Reply from 104.16.132.229: bytes=32 time=13ms TTL=57

Ping statistics for 104.16.132.229:
    Packets: Sent = 4, Received = 4, Lost = 0 (0% loss),
Approximate round trip times in milli-seconds:
    Minimum = 9ms, Maximum = 13ms, Average = 11ms
"#;

        let result = parse_ping(text, "cloudflare.com");

        assert!(result.ok);
        assert_eq!(result.target, "cloudflare.com");
        assert_eq!(result.resolved_ip.as_deref(), Some("104.16.132.229"));
        assert_eq!(result.sent, 4);
        assert_eq!(result.received, 4);
        assert!(approx(result.loss_percent, 0.0));
        assert!(approx(result.min_ms.unwrap(), 9.0));
        assert!(approx(result.avg_ms.unwrap(), 11.0));
        assert!(approx(result.max_ms.unwrap(), 13.0));
        // Population std dev of [12, 10, 9, 13] around 11.
        assert!(approx(result.jitter_ms.unwrap(), 2.5f64.sqrt()));
        assert!(result.error.is_none());
    }

    #[test]
    fn reports_total_timeout_as_failure() {
        let text = r#"Pinging 10.255.255.1 with 32 bytes of data:
Request timed out.
Request timed out.
Request timed out.
Request timed out.

Ping statistics for 10.255.255.1:
    Packets: Sent = 4, Received = 0, Lost = 4 (100% loss),
"#;

        let result = parse_ping(text, "10.255.255.1");

        assert!(!result.ok);
        assert_eq!(result.sent, 4);
        assert_eq!(result.received, 0);
        assert!(approx(result.loss_percent, 100.0));
        assert!(result.min_ms.is_none());
        assert!(result.avg_ms.is_none());
        assert!(result.max_ms.is_none());
        assert!(result.jitter_ms.is_none());
        let error = result.error.unwrap();
        assert!(error.contains("timed out"), "unexpected error: {error}");
    }

    #[test]
    fn falls_back_to_summary_when_replies_are_missing() {
        let text = r#"Pinging 1.1.1.1 with 32 bytes of data:

Ping statistics for 1.1.1.1:
    Packets: Sent = 4, Received = 4, Lost = 0 (0% loss),
Approximate round trip times in milli-seconds:
    Minimum = 8ms, Maximum = 14ms, Average = 11ms
"#;

        let result = parse_ping(text, "1.1.1.1");

        assert!(result.ok);
        assert_eq!(result.sent, 4);
        assert_eq!(result.received, 4);
        assert!(approx(result.loss_percent, 0.0));
        assert!(approx(result.min_ms.unwrap(), 8.0));
        assert!(approx(result.avg_ms.unwrap(), 11.0));
        assert!(approx(result.max_ms.unwrap(), 14.0));
        assert!(result.jitter_ms.is_none());
        assert!(result.error.is_none());
    }

    #[test]
    fn parses_linux_output_and_uses_samples_over_summary() {
        let text = r#"PING cloudflare.com (104.16.132.229) 56(84) bytes of data.
64 bytes from 104.16.132.229: icmp_seq=1 ttl=57 time=12.3 ms
64 bytes from 104.16.132.229: icmp_seq=2 ttl=57 time=14.1 ms
64 bytes from 104.16.132.229: icmp_seq=3 ttl=57 time=10.2 ms

--- cloudflare.com ping statistics ---
3 packets transmitted, 3 received, 0% packet loss, time 2003ms
rtt min/avg/max/mdev = 10.200/12.200/14.100/1.600 ms
"#;

        let result = parse_ping(text, "cloudflare.com");

        assert!(result.ok);
        assert_eq!(result.resolved_ip.as_deref(), Some("104.16.132.229"));
        assert_eq!(result.sent, 3);
        assert_eq!(result.received, 3);
        assert!(approx(result.loss_percent, 0.0));
        assert!(approx(result.min_ms.unwrap(), 10.2));
        assert!(approx(result.avg_ms.unwrap(), 12.2));
        assert!(approx(result.max_ms.unwrap(), 14.1));
        // Population std dev of [12.3, 14.1, 10.2] around 12.2.
        assert!(approx(result.jitter_ms.unwrap(), 2.54f64.sqrt()));
        assert!(result.error.is_none());
    }

    #[test]
    fn handles_partial_loss_and_mixed_replies() {
        let text = r#"Pinging 8.8.8.8 with 32 bytes of data:
Reply from 8.8.8.8: bytes=32 time=14ms TTL=117
Request timed out.
Reply from 8.8.8.8: bytes=32 time=15ms TTL=117

Ping statistics for 8.8.8.8:
    Packets: Sent = 3, Received = 2, Lost = 1 (33% loss),
Approximate round trip times in milli-seconds:
    Minimum = 14ms, Maximum = 15ms, Average = 14ms
"#;

        let result = parse_ping(text, "8.8.8.8");

        assert!(result.ok);
        assert_eq!(result.sent, 3);
        assert_eq!(result.received, 2);
        assert!(approx(result.loss_percent, 33.0));
        assert!(approx(result.min_ms.unwrap(), 14.0));
        assert!(approx(result.avg_ms.unwrap(), 14.5));
        assert!(approx(result.max_ms.unwrap(), 15.0));
        assert!(approx(result.jitter_ms.unwrap(), 0.5));
        assert!(result.error.is_none());
    }

    #[test]
    fn extracts_reply_ip_when_header_is_absent() {
        let text = r#"Reply from 203.0.113.7: bytes=32 time=5ms TTL=55
Reply from 203.0.113.7: bytes=32 time=7ms TTL=55

Ping statistics for 203.0.113.7:
    Packets: Sent = 2, Received = 2, Lost = 0 (0% loss),
"#;

        let result = parse_ping(text, "example.net");

        assert!(result.ok);
        assert_eq!(result.resolved_ip.as_deref(), Some("203.0.113.7"));
        assert!(approx(result.avg_ms.unwrap(), 6.0));
    }

    #[test]
    fn reports_unreachable_destination() {
        let text = r#"Pinging 192.168.250.1 with 32 bytes of data:
Reply from 192.168.1.1: Destination host unreachable.
Reply from 192.168.1.1: Destination host unreachable.

Ping statistics for 192.168.250.1:
    Packets: Sent = 2, Received = 0, Lost = 2 (100% loss),
"#;

        let result = parse_ping(text, "192.168.250.1");

        assert!(!result.ok);
        assert_eq!(result.received, 0);
        assert!(approx(result.loss_percent, 100.0));
        // The replying router must not be published as the resolved target.
        assert_eq!(result.resolved_ip.as_deref(), Some("192.168.250.1"));
        assert_eq!(result.error.as_deref(), Some("destination unreachable"));
    }

    #[test]
    fn does_not_publish_unreachable_router_as_resolved_ip() {
        let text = r#"Pinging unreachable.example with 32 bytes of data:
Reply from 192.168.1.1: Destination host unreachable.

Ping statistics for 192.168.250.1:
    Packets: Sent = 1, Received = 0, Lost = 1 (100% loss),
"#;

        let result = parse_ping(text, "unreachable.example");

        // 192.168.1.1 is the router reporting the failure, not the target.
        assert_eq!(result.resolved_ip, None);
        assert!(!result.ok);
    }

    #[test]
    fn derives_partial_loss_from_localized_windows_output() {
        let text = r#"正在 Ping 8.8.8.8 具有 32 字节的数据:
来自 8.8.8.8 的回复: 字节=32 时间=15ms TTL=117
请求超时。
来自 8.8.8.8 的回复: 字节=32 时间=16ms TTL=117

8.8.8.8 的 Ping 统计信息:
    数据包: 已发送 = 3，已接收 = 2，丢失 = 1 (33% 丢失)，
往返行程的估计时间(以毫秒为单位):
    最短 = 15ms，最长 = 16ms，平均 = 15ms
"#;

        let result = parse_ping(text, "8.8.8.8");

        // The localized summary matches none of the English keywords, so the
        // counts come from the per-request lines: two replies and one timeout.
        assert!(result.ok);
        assert_eq!(result.sent, 3);
        assert_eq!(result.received, 2);
        assert!(
            result.loss_percent > 0.0,
            "partial loss was reported as {}",
            result.loss_percent
        );
        assert!(approx(result.loss_percent, 100.0 / 3.0));
        assert!(approx(result.min_ms.unwrap(), 15.0));
        assert!(approx(result.avg_ms.unwrap(), 15.5));
        assert!(approx(result.max_ms.unwrap(), 16.0));
        assert!(approx(result.jitter_ms.unwrap(), 0.5));
    }

    #[test]
    fn reports_host_not_found() {
        let text = r#"Pinging badhost with 32 bytes of data:
Ping request could not find host badhost. Please check the name and try again.
"#;

        let result = parse_ping(text, "badhost");

        assert!(!result.ok);
        assert_eq!(result.sent, 0);
        assert_eq!(result.received, 0);
        assert!(approx(result.loss_percent, 100.0));
        assert_eq!(result.error.as_deref(), Some("host not found"));
    }

    #[test]
    fn survives_garbage_and_malformed_lines() {
        let text = r#"Pinging badhost with 32 bytes of data:
Reply from 999.999.999.999: bytes=32 time=ms TTL=54
Ping statistics for badhost:
    Packets: Sent = x, Received = y, Lost = z (n% loss)
"#;

        let result = parse_ping(text, "badhost");

        assert!(!result.ok);
        assert_eq!(result.sent, 0);
        assert_eq!(result.received, 0);
        assert!(approx(result.loss_percent, 100.0));
        assert!(result.error.is_some());

        let empty = parse_ping("", "example.com");
        assert!(!empty.ok);
        assert!(approx(empty.loss_percent, 100.0));
        assert_eq!(empty.error.as_deref(), Some("no ping output"));
    }

    #[test]
    fn failed_run_reports_zero_sent_and_zero_loss() {
        let result = failed(
            "example.com".to_string(),
            "failed to run ping: program not found".to_string(),
        );

        assert!(!result.ok);
        assert_eq!(result.sent, 0);
        assert_eq!(result.received, 0);
        assert!(approx(result.loss_percent, 0.0));
        assert_eq!(
            result.error.as_deref(),
            Some("failed to run ping: program not found")
        );
    }

    #[test]
    fn parses_sub_millisecond_reply() {
        let text = r#"Pinging 1.1.1.1 with 32 bytes of data:
Reply from 1.1.1.1: bytes=32 time<1ms TTL=64

Ping statistics for 1.1.1.1:
    Packets: Sent = 1, Received = 1, Lost = 0 (0% loss),
"#;

        let result = parse_ping(text, "1.1.1.1");

        assert!(result.ok);
        // `time<1ms` only bounds the reply from above; half the bound is the
        // documented estimate, and a single sample has zero deviation.
        assert!(approx(result.min_ms.unwrap(), 0.5));
        assert!(approx(result.avg_ms.unwrap(), 0.5));
        assert!(approx(result.max_ms.unwrap(), 0.5));
        assert!(approx(result.jitter_ms.unwrap(), 0.0));
    }
}
