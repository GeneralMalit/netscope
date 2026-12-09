//! Traceroute collection and parsing.
//!
//! Windows uses `tracert -d -h <max_hops> -w 1000 <target>`; other platforms
//! use `traceroute -n -m <max_hops> -w 1 <target>`.  Parsing is pure so the
//! command output can be exercised with fixtures without a network.

use std::net::IpAddr;

use tokio::process::Command;

use crate::types::TraceHop;

/// Run a traceroute and return its hops in wire order.
pub async fn collect(target: &str, max_hops: u32) -> anyhow::Result<Vec<TraceHop>> {
    let max = max_hops.to_string();

    // Both branches are compiled everywhere: the executable name is just a
    // string, so the module stays portable while using the right flags.
    let output = if cfg!(windows) {
        Command::new("tracert")
            .arg("-d")
            .arg("-h")
            .arg(&max)
            .arg("-w")
            .arg("1000")
            .arg(target)
            .output()
            .await?
    } else {
        Command::new("traceroute")
            .arg("-n")
            .arg("-m")
            .arg(&max)
            .arg("-w")
            .arg("1")
            .arg(target)
            .output()
            .await?
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let hops = parse_tracert(&stdout);
    if hops.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let detail: String = detail.chars().take(400).collect();
        anyhow::bail!(
            "no trace hops for {target} (status {:?}): {}",
            output.status.code(),
            detail
        );
    }
    Ok(hops)
}

/// Parse `tracert -d` / `traceroute -n` text into ordered hops.
///
/// Each hop carries up to three probes: `Some(ms)` for a reply, `None` for a
/// `*`/lost probe.  Headers, blank lines, localized messages and ANSI
/// decoration are ignored; a hop with no usable address keeps `address = None`.
pub fn parse_tracert(text: &str) -> Vec<TraceHop> {
    let clean = strip_ansi(text);
    let mut hops = Vec::new();

    for raw_line in clean.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }

        // Hop lines begin with an ASCII hop number followed by whitespace.
        let digits_end = line
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(line.len());
        if digits_end == 0 {
            continue;
        }
        let hop: u32 = match line[..digits_end].parse() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let body = line[digits_end..].trim();
        if body.is_empty() {
            continue;
        }

        let (probes, address) = parse_hop_body(body);
        hops.push(TraceHop {
            hop,
            probes,
            address,
        });
    }

    hops
}

/// Extract the RTT probes and address from the part of a line after its number.
fn parse_hop_body(body: &str) -> (Vec<Option<f64>>, Option<String>) {
    let words: Vec<&str> = body.split_whitespace().collect();
    let mut probes: Vec<Option<f64>> = Vec::new();
    let mut explicit_addr: Option<String> = None;
    let mut plain: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < words.len() {
        let word = words[i];

        // `hostname (1.2.3.4)` (traceroute) or `name [1.2.3.4]` (tracert).
        if word.len() > 2
            && ((word.starts_with('(') && word.ends_with(')'))
                || (word.starts_with('[') && word.ends_with(']')))
        {
            explicit_addr = Some(word[1..word.len() - 1].to_string());
            i += 1;
            continue;
        }

        if word == "*" {
            push_loss(&mut probes);
            i += 1;
            continue;
        }

        // `<1 ms` is the Windows shorthand for a sub-millisecond reply. Only
        // the bound is known, so report half of it (0.5 ms for `<1 ms`).
        if let Some(number) = word.strip_prefix('<') {
            if let Ok(value) = number.parse::<f64>() {
                if i + 1 < words.len() && words[i + 1].eq_ignore_ascii_case("ms") {
                    push_probe(&mut probes, value / 2.0);
                    i += 2;
                    continue;
                }
            }
        }

        // Plain times: `9 ms`, `1.234 ms`.
        if let Ok(value) = word.parse::<f64>() {
            if i + 1 < words.len() && words[i + 1].eq_ignore_ascii_case("ms") {
                push_probe(&mut probes, value);
                i += 2;
                continue;
            }
        }

        plain.push(word);
        i += 1;
    }

    let plain_text = plain.join(" ").to_ascii_lowercase();
    let failure = [
        "timed out",
        "unreachable",
        "request",
        "expired",
        "no route",
        "complete",
        "failed",
    ]
    .iter()
    .any(|phrase| plain_text.contains(phrase));

    let address = if failure {
        None
    } else {
        // Only real IP literals are addresses: this rejects `!H`/`!N` ICMP
        // annotations and other diagnostics that would otherwise win because
        // they are the last plain token on the line.
        explicit_addr
            .and_then(|token| ip_candidate(&token))
            .or_else(|| plain.iter().rev().find_map(|token| ip_candidate(token)))
    };

    (probes, address)
}

/// Keep at most three probes per hop, as tracert/traceroute send three by default.
fn push_probe(probes: &mut Vec<Option<f64>>, value: f64) {
    if probes.len() < 3 {
        probes.push(Some(value));
    }
}

fn push_loss(probes: &mut Vec<Option<f64>>) {
    if probes.len() < 3 {
        probes.push(None);
    }
}

/// Normalize `token` to an IP address when it is one, after removing quotes,
/// brackets, punctuation and trailing diagnostics. `!H`/`!N` ICMP annotations
/// and other text can never be mistaken for a hop address.
fn ip_candidate(token: &str) -> Option<String> {
    fn trim(text: &str) -> &str {
        text.trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | '`' | '[' | ']' | '(' | ')' | '{' | '}' | ',' | ';' | '.'
            )
        })
    }

    let trimmed = trim(token);
    // `10.0.0.1(!H)` / `10.0.0.1(网关)`: keep the part before the group.
    let core = trimmed.split('(').next().unwrap_or(trimmed);
    // `10.0.0.1!H`: drop the annotation suffix.
    let core = core.split('!').next().unwrap_or(core);
    // Link-local IPv6 hops may carry a scope suffix (`fe80::1%12`).
    let core = core.split('%').next().unwrap_or(core);
    trim(core).parse::<IpAddr>().ok().map(|ip| ip.to_string())
}

/// Remove SGR/CSI (`ESC [ .. final`) and OSC (`ESC ] .. BEL/ST`) sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                let mut prev = '\x1b';
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '\x07' || (prev == '\x1b' && next == '\\') {
                        break;
                    }
                    prev = next;
                }
            }
            _ => {}
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::parse_tracert;

    #[test]
    fn parses_windows_tracert_d_output() {
        let text = concat!(
            "Tracing route to 1.1.1.1 over a maximum of 30 hops\r\n",
            "\r\n",
            "  1    <1 ms    <1 ms    <1 ms  192.168.1.1\r\n",
            "  2     9 ms     8 ms     9 ms  10.0.0.1\r\n",
            "  3     *        *        *     Request timed out.\r\n",
            "  4    12 ms     *       13 ms  172.16.0.1\r\n",
            "\r\n",
            "Trace complete.\r\n",
        );

        let hops = parse_tracert(text);
        assert_eq!(hops.len(), 4);
        assert_eq!(
            hops.iter().map(|h| h.hop).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(hops[0].probes, vec![Some(0.5), Some(0.5), Some(0.5)]);
        assert_eq!(hops[0].address.as_deref(), Some("192.168.1.1"));
        assert_eq!(hops[1].probes, vec![Some(9.0), Some(8.0), Some(9.0)]);
        assert_eq!(hops[1].address.as_deref(), Some("10.0.0.1"));
        assert_eq!(hops[2].probes, vec![None, None, None]);
        assert_eq!(hops[2].address, None);
        assert_eq!(hops[3].probes, vec![Some(12.0), None, Some(13.0)]);
        assert_eq!(hops[3].address.as_deref(), Some("172.16.0.1"));
    }

    #[test]
    fn ignores_ansi_localized_headers_and_malformed_lines() {
        let text = concat!(
            "\x1b[1m\x1b[36mTracing route to cloudflare.com\x1b[0m\r\n",
            "\r\n",
            "  1    <1 ms    <1 ms    <1 ms  10.0.0.1\r\n",
            "  2     *        *        *     请求超时。\r\n",
            "  not a hop line\r\n",
            "  3    15 ms    14 ms  10.0.0.2\r\n",
            "Trace complete.\r\n",
        );

        let hops = parse_tracert(text);
        assert_eq!(hops.len(), 3);
        assert_eq!(hops[0].probes, vec![Some(0.5), Some(0.5), Some(0.5)]);
        assert_eq!(hops[0].address.as_deref(), Some("10.0.0.1"));
        assert_eq!(hops[1].probes, vec![None, None, None]);
        assert_eq!(hops[1].address, None);
        assert_eq!(hops[2].probes, vec![Some(15.0), Some(14.0)]);
        assert_eq!(hops[2].address.as_deref(), Some("10.0.0.2"));
    }

    #[test]
    fn parses_traceroute_n_output_and_keeps_input_order() {
        let text = concat!(
            "traceroute to 1.1.1.1 (1.1.1.1), 30 hops max, 60 byte packets\n",
            " 1  192.168.1.1 (192.168.1.1)  1.234 ms  0.987 ms  1.001 ms\n",
            " 2  * * *\n",
            " 3  10.0.0.1 (10.0.0.1)  5.600 ms  5.700 ms  5.800 ms\n",
        );

        let hops = parse_tracert(text);
        assert_eq!(hops.len(), 3);
        assert_eq!(
            hops.iter().map(|h| h.hop).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(hops[0].address.as_deref(), Some("192.168.1.1"));
        assert!((hops[0].probes[0].unwrap() - 1.234).abs() < 1e-9);
        assert_eq!(hops[1].probes, vec![None, None, None]);
        assert_eq!(hops[1].address, None);
        assert_eq!(hops[2].address.as_deref(), Some("10.0.0.1"));
    }

    #[test]
    fn truncates_more_than_three_probes() {
        let text = "  1   1 ms   2 ms   3 ms   4 ms  192.168.1.1\n";
        let hops = parse_tracert(text);
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].probes, vec![Some(1.0), Some(2.0), Some(3.0)]);
        assert_eq!(hops[0].address.as_deref(), Some("192.168.1.1"));
    }

    #[test]
    fn ignores_icmp_annotations_when_picking_hop_addresses() {
        let text = concat!(
            " 1  192.168.1.1  0.412 ms  0.398 ms  0.387 ms\n",
            " 2  10.0.0.1  1.204 ms !H  1.198 ms !H  1.211 ms !H\n",
            " 3  10.0.0.2(10.0.0.2)  2.301 ms !N  2.288 ms !N  2.300 ms !N\n",
            " 4  * * !H\n",
        );

        let hops = parse_tracert(text);
        assert_eq!(hops.len(), 4);
        assert_eq!(hops[0].address.as_deref(), Some("192.168.1.1"));
        assert_eq!(hops[1].address.as_deref(), Some("10.0.0.1"));
        assert_eq!(hops[2].address.as_deref(), Some("10.0.0.2"));
        assert_eq!(hops[3].address, None);
        assert_eq!(hops[1].probes, vec![Some(1.204), Some(1.198), Some(1.211)]);
    }
}
