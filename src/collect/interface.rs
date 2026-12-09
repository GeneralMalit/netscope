//! Network interface discovery from `ipconfig /all` (Windows) or `ip -o addr` (Unix).

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use anyhow::Context;

use crate::types::InterfaceInfo;

/// What a bare, indented continuation line belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuation {
    None,
    Dns,
    Gateway,
    Ipv4,
    Ipv6,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddrKind {
    Any,
    V4,
    V6,
}

/// Run the platform's interface-listing command; only a spawn failure is an error.
/// A non-zero exit status still yields whatever text was produced.
pub async fn collect() -> anyhow::Result<Vec<InterfaceInfo>> {
    if cfg!(windows) {
        // Running through `cmd` with `chcp 65001` makes both tools emit UTF-8,
        // so localized labels survive `from_utf8_lossy` instead of becoming
        // U+FFFD replacement characters.
        let output = match tokio::process::Command::new("cmd")
            .args(["/c", "chcp 65001 >nul && ipconfig /all"])
            .output()
            .await
        {
            Ok(out) => out,
            Err(_) => tokio::process::Command::new("ipconfig")
                .arg("/all")
                .output()
                .await
                .context("failed to spawn ipconfig /all")?,
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let mut interfaces = parse_ipconfig_all(&text);

        // Best effort: ipconfig has the addresses, netsh has the real
        // administrative/operational states. Do not fail if netsh is absent.
        let netsh_output = match tokio::process::Command::new("cmd")
            .args(["/c", "chcp 65001 >nul && netsh interface show interface"])
            .output()
            .await
        {
            Ok(out) => Some(out),
            Err(_) => tokio::process::Command::new("netsh")
                .args(["interface", "show", "interface"])
                .output()
                .await
                .ok(),
        };
        if let Some(out) = netsh_output {
            let states = parse_netsh_interface(&String::from_utf8_lossy(&out.stdout));
            for iface in &mut interfaces {
                if let Some((admin, oper)) = lookup_states(&states, &iface.name) {
                    iface.admin_state = admin.to_owned();
                    iface.oper_state = oper.to_owned();
                }
            }
        }
        Ok(interfaces)
    } else {
        let output = tokio::process::Command::new("ip")
            .args(["-o", "addr", "show"])
            .output()
            .await
            .context("failed to spawn ip -o addr show")?;
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(parse_ip_addr(&text))
    }
}

/// Parse `ipconfig /all` output into one record per adapter block.
///
/// Keys are matched tolerantly (English and common localized labels, plus
/// value shapes) so partially translated Windows builds still work.
pub fn parse_ipconfig_all(text: &str) -> Vec<InterfaceInfo> {
    let mut interfaces: Vec<InterfaceInfo> = Vec::new();
    let mut current: Option<InterfaceInfo> = None;
    let mut continuation = Continuation::None;

    for raw in text.lines() {
        let normalized = normalize_line(raw);
        let line: &str = &normalized;

        if line.trim().is_empty() {
            // A blank line separates fields within an adapter block; it must
            // not flush the record (ipconfig emits one after every header).
            continuation = Continuation::None;
            continue;
        }

        if let Some(name) = adapter_name(line) {
            if let Some(iface) = current.take() {
                interfaces.push(finalize(iface));
            }
            current = Some(InterfaceInfo {
                name,
                ..Default::default()
            });
            continuation = Continuation::None;
            continue;
        }

        // Skip the global "Windows IP Configuration" section.
        let Some(iface) = current.as_mut() else {
            continue;
        };

        if let Some((label, value)) = split_field(line) {
            continuation = apply_field(iface, label, value);
            continue;
        }

        // Indented value with no label: another DNS server, gateway, etc.
        let value = line.trim();
        if value.is_empty() {
            continue;
        }
        match continuation {
            Continuation::Dns => push_address(&mut iface.dns_servers, value, AddrKind::Any),
            Continuation::Gateway => {
                if iface.gateway.is_none() {
                    if let Some(addr) = gateway_token(value) {
                        iface.gateway = Some(addr.to_owned());
                    }
                }
            }
            Continuation::Ipv4 => push_address(&mut iface.ipv4, value, AddrKind::V4),
            Continuation::Ipv6 => push_address(&mut iface.ipv6, value, AddrKind::V6),
            Continuation::None => {}
        }
    }

    if let Some(iface) = current.take() {
        interfaces.push(finalize(iface));
    }
    interfaces
}

/// Normalize CRLF leftovers, trailing spaces and full-width colons.
fn normalize_line(raw: &str) -> Cow<'_, str> {
    let line = raw.trim_end_matches('\r').trim_end();
    if line.contains('：') {
        Cow::Owned(line.replace('：', ":"))
    } else {
        Cow::Borrowed(line)
    }
}

/// An adapter header is an unindented line ending in a colon. Strip the
/// localized adapter-kind prefix ("Ethernet adapter ...", "以太网适配器 ...").
fn adapter_name(line: &str) -> Option<String> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let stripped = line.strip_suffix(':')?;
    let raw = stripped.trim();
    if raw.is_empty() {
        return None;
    }

    let lower = raw.to_ascii_lowercase();
    let start = lower
        .rfind("adapter")
        .map(|i| i + "adapter".len())
        .or_else(|| raw.rfind("适配器").map(|i| i + "适配器".len()));
    let name = match start {
        Some(i) if i < raw.len() => raw[i..].trim(),
        _ => raw,
    };
    if name.is_empty() {
        Some(raw.to_owned())
    } else {
        Some(name.to_owned())
    }
}

/// Split a formatted `label . . . : value` line, tolerating tabs and
/// IPv6 colons in the value.
fn split_field(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte != b':' {
            continue;
        }
        match bytes.get(i + 1).copied() {
            // A field left empty by ipconfig ends with the separator colon.
            None => return Some((line[..i].trim(), "")),
            Some(b' ' | b'\t') => return Some((line[..i].trim(), line[i + 1..].trim())),
            Some(_) => {}
        }
    }
    None
}

fn apply_field(iface: &mut InterfaceInfo, raw_label: &str, value: &str) -> Continuation {
    let label = raw_label.to_ascii_lowercase();
    let lower_value = value.to_ascii_lowercase();

    if label.contains("physical")
        || label.contains("mac")
        || label.contains("hardware")
        || label.contains("物理")
    {
        if iface.mac.is_empty() {
            if let Some(addr) = address_token(value) {
                if looks_like_mac(addr) {
                    iface.mac = addr.to_owned();
                }
            }
        }
        return Continuation::None;
    }

    if label.contains("ipv6") || label.contains("ip6") {
        push_address(&mut iface.ipv6, value, AddrKind::V6);
        return Continuation::Ipv6;
    }

    if label.contains("ipv4")
        || label.contains("ip4")
        || label.contains("ip address")
        || label.contains("ip 地址")
    {
        push_address(&mut iface.ipv4, value, AddrKind::V4);
        return Continuation::Ipv4;
    }

    if (label.contains("dns") || label.contains("名称服务器") || label.contains("域名服务器"))
        && !label.contains("suffix")
        && !label.contains("后缀")
    {
        push_address(&mut iface.dns_servers, value, AddrKind::Any);
        return Continuation::Dns;
    }

    if label.contains("gateway") || label.contains("网关") {
        if iface.gateway.is_none() {
            if let Some(addr) = gateway_token(value) {
                iface.gateway = Some(addr.to_owned());
            }
        }
        return Continuation::Gateway;
    }

    if label.contains("media state") || label.contains("媒体状态") || label.contains("连接状态")
    {
        if lower_value.contains("disconnect") || lower_value.contains("已断开") {
            iface.oper_state = "disconnected".to_owned();
        } else if lower_value.contains("connect") || lower_value.contains("已连接") {
            iface.oper_state = "connected".to_owned();
        }
        return Continuation::None;
    }

    if label.contains("link speed") {
        if iface.speed_mbps.is_none() {
            iface.speed_mbps = parse_speed_mbps(value);
        }
        return Continuation::None;
    }

    Continuation::None
}

/// Clean a single address token such as `192.168.1.10(Preferred)`.
fn clean_address(token: &str) -> &str {
    token
        .split('(')
        .next()
        .unwrap_or(token)
        .trim_end_matches([',', ';'])
        .trim()
}

/// First address token in a value such as `192.168.1.10(Preferred)`.
fn address_token(value: &str) -> Option<&str> {
    let addr = clean_address(value.split_whitespace().next()?);
    if addr.is_empty() {
        None
    } else {
        Some(addr)
    }
}

/// First IP-shaped token in a value, used for the default gateway.
fn gateway_token(value: &str) -> Option<&str> {
    value
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(clean_address)
        .find(|&addr| !addr.is_empty() && (looks_like_ipv4(addr) || looks_like_ipv6(addr)))
}

fn push_address(out: &mut Vec<String>, value: &str, kind: AddrKind) {
    // A field value may hold several addresses separated by spaces or commas.
    for token in value.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let addr = clean_address(token);
        if addr.is_empty() {
            continue;
        }
        let valid = match kind {
            AddrKind::V4 => looks_like_ipv4(addr),
            AddrKind::V6 => looks_like_ipv6(addr),
            AddrKind::Any => looks_like_ipv4(addr) || looks_like_ipv6(addr),
        };
        if valid {
            out.push(addr.to_owned());
        }
    }
}

fn looks_like_ipv4(addr: &str) -> bool {
    addr.parse::<Ipv4Addr>().is_ok()
}

fn looks_like_ipv6(addr: &str) -> bool {
    let addr = addr.split('%').next().unwrap_or(addr);
    addr.parse::<Ipv6Addr>().is_ok()
}

/// Exactly six dash-separated hex groups (`00-11-22-33-44-55`). Longer
/// dash-separated hex strings (DHCPv6 DUIDs) must not pass.
fn looks_like_mac(addr: &str) -> bool {
    let mut groups = 0;
    for group in addr.split('-') {
        groups += 1;
        if group.len() != 2 || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    groups == 6
}

fn finalize(mut iface: InterfaceInfo) -> InterfaceInfo {
    iface.dns_servers = dedupe_ci(iface.dns_servers);
    iface.ipv4 = dedupe_ci(iface.ipv4);
    iface.ipv6 = dedupe_ci(iface.ipv6);
    iface
}

/// Order-preserving, case-insensitive dedupe.
fn dedupe_ci(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        if out.iter().any(|seen| seen.eq_ignore_ascii_case(&value)) {
            continue;
        }
        out.push(value);
    }
    out
}

/// Parse `100 Mbps`, `1 Gbps` or `2.5 Gbps` into megabits per second.
fn parse_speed_mbps(value: &str) -> Option<u64> {
    let lower = value.trim().to_ascii_lowercase();
    let (number, multiplier) = lower
        .strip_suffix("gbps")
        .map(|number| (number.trim(), 1000u64))
        .or_else(|| {
            lower
                .strip_suffix("mbps")
                .map(|number| (number.trim(), 1u64))
        })?;
    let rate: f64 = number.parse().ok()?;
    if !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    Some((rate * multiplier as f64).round() as u64)
}

/// Parse the best-effort `netsh interface show interface` table.
fn parse_netsh_interface(text: &str) -> HashMap<String, (String, String)> {
    let mut states = HashMap::new();
    let mut header_seen = false;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if !header_seen {
            header_seen = true;
            continue;
        }
        if line.starts_with('-') || line.starts_with('=') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let name = fields[3..].join(" ");
        if !name.is_empty() {
            states.insert(name, (fields[0].to_owned(), fields[1].to_owned()));
        }
    }
    states
}

fn lookup_states<'a>(
    states: &'a HashMap<String, (String, String)>,
    name: &str,
) -> Option<(&'a str, &'a str)> {
    states
        .iter()
        .find(|(key, _)| names_match(key, name))
        .map(|(_, v)| (v.0.as_str(), v.1.as_str()))
}

/// Compare names ignoring ASCII case and normalizing whitespace runs.
fn names_match(a: &str, b: &str) -> bool {
    let mut a_parts = a.split_whitespace();
    let mut b_parts = b.split_whitespace();
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x.eq_ignore_ascii_case(y) => {}
            _ => return false,
        }
    }
}

/// Unix fallback: parse `ip -o addr show` into address-only records.
fn parse_ip_addr(text: &str) -> Vec<InterfaceInfo> {
    let mut interfaces: Vec<InterfaceInfo> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(index) = parts.next() else {
            continue;
        };
        if !index.ends_with(':') {
            continue;
        }
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_end_matches(':');
        if name.is_empty() {
            continue;
        }
        let pos = match interfaces.iter().position(|i| i.name == name) {
            Some(pos) => pos,
            None => {
                interfaces.push(InterfaceInfo {
                    name: name.to_owned(),
                    ..Default::default()
                });
                interfaces.len() - 1
            }
        };
        while let Some(token) = parts.next() {
            let kind = match token {
                "inet" => AddrKind::V4,
                "inet6" => AddrKind::V6,
                _ => continue,
            };
            if let Some(addr) = parts.next() {
                let addr = addr.split('/').next().unwrap_or(addr);
                match kind {
                    AddrKind::V4 => push_address(&mut interfaces[pos].ipv4, addr, AddrKind::V4),
                    AddrKind::V6 => push_address(&mut interfaces[pos].ipv6, addr, AddrKind::V6),
                    AddrKind::Any => {}
                }
            }
        }
    }
    interfaces.into_iter().map(finalize).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_adapters_with_crlf_and_multiline_dns() {
        let fixture = [
            "Windows IP Configuration",
            "",
            "Ethernet adapter Ethernet:",
            "",
            "   Description . . . . . . . . . . . : Intel(R) Ethernet Controller",
            "   Physical Address. . . . . . . . . : 00-11-22-33-44-55",
            "   DHCP Enabled. . . . . . . . . . . : Yes",
            "   Autoconfiguration Enabled . . . . : Yes",
            "   IPv4 Address. . . . . . . . . . . : 192.168.1.20(Preferred)",
            "   Subnet Mask . . . . . . . . . . . : 255.255.255.0",
            "   Default Gateway . . . . . . . . . : 192.168.1.1",
            "   DHCP Server . . . . . . . . . . . : 192.168.1.1",
            "   DNS Servers . . . . . . . . . . . : 1.1.1.1",
            "                                       8.8.8.8",
            "",
            "Wireless LAN adapter Wi-Fi:",
            "",
            "   Physical Address. . . . . . . . . : AA-BB-CC-DD-EE-FF",
            "   DHCP Enabled. . . . . . . . . . . : No",
            "   IPv6 Address. . . . . . . . . . . : 2001:db8::5(Preferred)",
            "   Link-local IPv6 Address . . . . . : fe80::1234%12(Preferred)",
            "   IPv4 Address. . . . . . . . . . . : 10.0.0.7(Preferred)",
            "   Default Gateway . . . . . . . . . : 10.0.0.1",
            "   DNS Servers . . . . . . . . . . . : 9.9.9.9",
            "",
            "Ethernet adapter Ethernet 2:",
            "",
            "   Media State . . . . . . . . . . . : Media disconnected",
            "   Physical Address. . . . . . . . . : 00-11-22-33-44-56",
            "",
        ]
        .join("\r\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].name, "Ethernet");
        assert_eq!(parsed[0].mac, "00-11-22-33-44-55");
        assert_eq!(parsed[0].ipv4, vec!["192.168.1.20"]);
        assert!(parsed[0].ipv6.is_empty());
        assert_eq!(parsed[0].gateway.as_deref(), Some("192.168.1.1"));
        assert_eq!(parsed[0].dns_servers, vec!["1.1.1.1", "8.8.8.8"]);
        // DHCP Enabled is not an administrative state; only netsh supplies one.
        assert!(parsed[0].admin_state.is_empty());
        // Addresses alone do not prove the link is up.
        assert!(parsed[0].oper_state.is_empty());

        assert_eq!(parsed[1].name, "Wi-Fi");
        assert_eq!(parsed[1].ipv6, vec!["2001:db8::5", "fe80::1234%12"]);
        assert_eq!(parsed[1].gateway.as_deref(), Some("10.0.0.1"));
        assert!(parsed[1].admin_state.is_empty());
        assert!(parsed[1].oper_state.is_empty());

        assert_eq!(parsed[2].name, "Ethernet 2");
        assert_eq!(parsed[2].oper_state, "disconnected");
        assert!(parsed[2].ipv4.is_empty());
    }

    #[test]
    fn tolerates_localized_headers_full_width_colons_and_malformed_lines() {
        let fixture = [
            "Windows IP 配置",
            "",
            "以太网适配器 以太网：",
            "",
            "  连接特定的 DNS 后缀 . . . . . . . : ",
            "  物理地址. . . . . . . . . . . . . : 00-AA-BB-CC-DD-EE",
            "  IPv4 地址 . . . . . . . . . . . . : 172.16.0.9(首选)",
            "  IPv6 地址 . . . . . . . . . . . . : 2001:db8::9(首选)",
            "  默认网关 . . . . . . . . . . . . . : 172.16.0.1",
            "  DNS 服务器 . . . . . . . . . . . . : 1.0.0.1",
            "                                       8.8.4.4",
            "  媒体状态 . . . . . . . . . . . . . : 媒体已断开",
            "  this line has no field separator",
            "                                       ::not-an-address",
            "",
            "无线 LAN 适配器 Wi-Fi:",
            "",
            "  物理地址. . . . . . . . . . . . . : 11-22-33-44-55-66",
            "  IPv4 地址 . . . . . . . . . . . . : 10.10.10.2(首选)",
            "  默认网关 . . . . . . . . . . . . . : 10.10.10.1",
            "",
        ]
        .join("\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "以太网");
        assert_eq!(parsed[0].mac, "00-AA-BB-CC-DD-EE");
        assert_eq!(parsed[0].ipv4, vec!["172.16.0.9"]);
        assert_eq!(parsed[0].ipv6, vec!["2001:db8::9"]);
        assert_eq!(parsed[0].gateway.as_deref(), Some("172.16.0.1"));
        assert_eq!(parsed[0].dns_servers, vec!["1.0.0.1", "8.8.4.4"]);
        assert_eq!(parsed[0].oper_state, "disconnected");
        assert!(parsed[0].admin_state.is_empty());
        assert_eq!(parsed[1].name, "Wi-Fi");
        assert_eq!(parsed[1].mac, "11-22-33-44-55-66");
        assert_eq!(parsed[1].ipv4, vec!["10.10.10.2"]);
        assert_eq!(parsed[1].gateway.as_deref(), Some("10.10.10.1"));
    }

    #[test]
    fn parses_netsh_state_table() {
        let fixture = [
            "Admin State    State          Type             Interface Name",
            "-------------------------------------------------------------------------",
            "Enabled        Connected      Dedicated        Wi-Fi",
            "Disabled       Disconnected   Dedicated        Ethernet 2",
        ]
        .join("\r\n");
        let states = parse_netsh_interface(&fixture);
        assert_eq!(
            states["Wi-Fi"],
            ("Enabled".to_owned(), "Connected".to_owned())
        );
        assert_eq!(states["Ethernet 2"].1, "Disconnected");
        assert_eq!(
            lookup_states(&states, "wi-fi"),
            Some(("Enabled", "Connected"))
        );
    }

    #[test]
    fn parses_ip_addr_fallback() {
        let fixture = [
            "2: eth0    inet 192.168.1.5/24 brd 192.168.1.255 scope global dynamic eth0",
            "       valid_lft 86000sec preferred_lft 86000sec",
            "2: eth0    inet6 fe80::1234/64 scope link",
            "       valid_lft forever preferred_lft forever",
            "1: lo    inet 127.0.0.1/8 scope host lo",
        ]
        .join("\n");
        let parsed = parse_ip_addr(&fixture);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "eth0");
        assert_eq!(parsed[0].ipv4, vec!["192.168.1.5"]);
        assert_eq!(parsed[0].ipv6, vec!["fe80::1234"]);
        assert_eq!(parsed[1].name, "lo");
        assert_eq!(parsed[1].ipv4, vec!["127.0.0.1"]);
    }

    #[test]
    fn physical_address_is_not_clobbered_by_dhcpv6_duid() {
        let fixture = [
            "Windows IP Configuration",
            "",
            "Ethernet adapter Ethernet:",
            "",
            "   Description . . . . . . . . . . . : Intel(R) Ethernet Connection",
            "   Physical Address. . . . . . . . . : 3C-7C-3F-11-22-33",
            "   DHCP Enabled. . . . . . . . . . . : Yes",
            "   DHCPv6 Client DUID. . . . . . . . : 00-01-00-01-2A-3B-4C-5D-3C-7C-3F-11-22-33",
            "   DHCPv6 IAID . . . . . . . . . . . : 123456789",
            "   IPv4 Address. . . . . . . . . . . : 192.168.1.50(Preferred)",
            "   Default Gateway . . . . . . . . . : 192.168.1.1",
            "",
            "Wireless LAN adapter Wi-Fi:",
            "",
            "   Physical Address. . . . . . . . . : AA-BB-CC-DD-EE-FF",
            "   DHCPv6 Client DUID. . . . . . . . : 00-01-00-01-2A-3B-4C-5D-AA-BB-CC-DD-EE-FF",
            "",
            "Ethernet adapter DUID Only:",
            "",
            "   DHCPv6 Client DUID. . . . . . . . : 00-01-00-01-2A-3B-4C-5D-00-11-22-33-44-55",
            "",
        ]
        .join("\r\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].mac, "3C-7C-3F-11-22-33");
        assert_eq!(parsed[1].mac, "AA-BB-CC-DD-EE-FF");
        assert_eq!(parsed[2].mac, "");
        assert_eq!(parsed[0].ipv4, vec!["192.168.1.50"]);
        assert_eq!(parsed[0].gateway.as_deref(), Some("192.168.1.1"));
    }

    #[test]
    fn splits_multi_address_lines_and_dedupes() {
        let fixture = [
            "Ethernet adapter Ethernet:",
            "",
            "   DNS Servers . . . . . . . . . . . : 1.1.1.1, 8.8.8.8; 9.9.9.9",
            "                                       1.1.1.1",
            "   IPv4 Address. . . . . . . . . . . : 192.168.1.20(Preferred) 192.168.1.21(Preferred) 192.168.1.20(Preferred)",
            "   IPv6 Address. . . . . . . . . . . : 2001:DB8::5(Preferred) 2001:db8::5(Preferred)",
            "   Default Gateway . . . . . . . . . : 192.168.1.1 2001:db8::1",
            "",
        ]
        .join("\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].dns_servers, vec!["1.1.1.1", "8.8.8.8", "9.9.9.9"]);
        assert_eq!(parsed[0].ipv4, vec!["192.168.1.20", "192.168.1.21"]);
        assert_eq!(parsed[0].ipv6, vec!["2001:DB8::5"]);
        assert_eq!(parsed[0].gateway.as_deref(), Some("192.168.1.1"));
        assert!(parsed[0].admin_state.is_empty());
        assert!(parsed[0].oper_state.is_empty());
    }

    #[test]
    fn empty_gateway_field_resets_continuation() {
        let fixture = [
            "Ethernet adapter Ethernet:",
            "",
            "   DNS Servers . . . . . . . . . . . : 1.1.1.1",
            "   Default Gateway . . . . . . . . . :",
            "   fe80::1%12",
            "",
        ]
        .join("\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].dns_servers, vec!["1.1.1.1"]);
        assert_eq!(parsed[0].gateway.as_deref(), Some("fe80::1%12"));
    }

    #[test]
    fn split_field_accepts_empty_values_and_ipv6_values() {
        assert_eq!(
            split_field("   DNS Servers : 1.1.1.1"),
            Some(("DNS Servers", "1.1.1.1"))
        );
        assert_eq!(
            split_field("   Default Gateway . . :"),
            Some(("Default Gateway . .", ""))
        );
        assert_eq!(
            split_field("   IPv6 Address. . . : 2001:db8::5"),
            Some(("IPv6 Address. . .", "2001:db8::5"))
        );
        assert_eq!(split_field("this line has no separator"), None);
    }

    #[test]
    fn lookup_states_matches_exact_names_only() {
        let mut states = HashMap::new();
        states.insert(
            "Wi-Fi".to_owned(),
            ("Enabled".to_owned(), "Connected".to_owned()),
        );
        states.insert(
            "Ethernet 2".to_owned(),
            ("Disabled".to_owned(), "Disconnected".to_owned()),
        );

        assert_eq!(
            lookup_states(&states, "wi-fi"),
            Some(("Enabled", "Connected"))
        );
        assert_eq!(
            lookup_states(&states, "  Wi-Fi  "),
            Some(("Enabled", "Connected"))
        );
        assert_eq!(
            lookup_states(&states, "Ethernet   2"),
            Some(("Disabled", "Disconnected"))
        );
        // No containment/suffix fallback: these previously matched a substring.
        assert_eq!(lookup_states(&states, "Wi-Fi 2"), None);
        assert_eq!(lookup_states(&states, "Ethernet"), None);
        assert_eq!(lookup_states(&states, "Ethernet 2 (Virtual)"), None);
    }

    #[test]
    fn validators_reject_non_addresses_and_long_hex_strings() {
        assert!(looks_like_ipv4("192.168.1.1"));
        assert!(!looks_like_ipv4("999.168.1.1"));
        assert!(!looks_like_ipv4("192.168.1"));
        assert!(looks_like_ipv6("2001:db8::5"));
        assert!(looks_like_ipv6("fe80::1234%12"));
        assert!(!looks_like_ipv6("2001:db8::5::6"));
        assert!(!looks_like_ipv6("::not-an-address"));

        assert!(looks_like_mac("00-11-22-33-44-55"));
        assert!(!looks_like_mac("00-11-22-33-44-55-66-77"));
        assert!(!looks_like_mac("00-11-22-33-44"));
        assert!(!looks_like_mac("00-11-22-33-44-555"));
    }

    #[test]
    fn parses_link_speed_into_mbps() {
        let fixture = [
            "Ethernet adapter Ethernet:",
            "",
            "   Link speed . . . . . . . . . . . : 1 Gbps",
            "",
            "Ethernet adapter Ethernet 2:",
            "",
            "   Link speed . . . . . . . . . . . : 100 Mbps",
            "",
            "Wireless LAN adapter Wi-Fi:",
            "",
            "   Physical Address. . . . . . . . . : AA-BB-CC-DD-EE-FF",
            "",
        ]
        .join("\r\n");

        let parsed = parse_ipconfig_all(&fixture);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].speed_mbps, Some(1000));
        assert_eq!(parsed[1].speed_mbps, Some(100));
        assert_eq!(parsed[2].speed_mbps, None);
        assert_eq!(parse_speed_mbps("2.5 Gbps"), Some(2500));
        assert_eq!(parse_speed_mbps("unknown"), None);
    }
}
