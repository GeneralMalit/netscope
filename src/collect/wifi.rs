use crate::types::WifiInfo;

/// Collect Wi-Fi state via `netsh wlan show interfaces` on Windows.
///
/// Returns `Ok(None)` on non-Windows hosts and when no wireless interface is
/// listed (including when the WLAN service is not running).
pub async fn collect() -> anyhow::Result<Option<WifiInfo>> {
    #[cfg(windows)]
    {
        // netsh writes in the console code page, so a non-English Windows
        // install produces mojibake when read as UTF-8. Run it under code page
        // 65001 like the interface collector; fall back to a direct call when
        // `cmd` itself cannot be spawned.
        let output = match tokio::process::Command::new("cmd")
            .args(["/c", "chcp 65001 >nul && netsh wlan show interfaces"])
            .output()
            .await
        {
            Ok(output) => output,
            Err(_) => {
                tokio::process::Command::new("netsh")
                    .args(["wlan", "show", "interfaces"])
                    .output()
                    .await?
            }
        };

        // netsh may exit non-zero while still printing a useful interface block,
        // and prints an explanatory message when WLAN is unavailable. Parsing
        // stdout handles both cases and yields `None` when nothing is listed.
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(parse_netsh_wlan(&text))
    }

    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// Parse the output of `netsh wlan show interfaces`.
///
/// Labels are matched case-insensitively and include the common Chinese
/// translations; labels that are not recognized at all fall back to the
/// documented field order. Blank values and malformed numbers are ignored
/// rather than causing a failure. `None` means no recognizable wireless
/// interface was listed.
pub fn parse_netsh_wlan(text: &str) -> Option<WifiInfo> {
    let mut infos: Vec<WifiInfo> = Vec::new();
    let mut current = WifiInfo::default();
    let mut position = 0usize;

    for raw_line in text.lines() {
        if raw_line.trim().is_empty() {
            // A blank line ends a block; the next one starts at `Name`.
            position = 0;
            continue;
        }

        let line = raw_line.trim();
        let Some((label, value)) = split_label(line) else {
            continue;
        };
        let label = label.trim();
        let value = value.trim();

        let field = match field_for_label(label) {
            Some(field) => {
                // A recognized label is authoritative, but keep the positional
                // cursor aligned so an unknown label after it lands right.
                if let Some(index) = LAYOUT.iter().position(|known| *known == field) {
                    position = position.max(index + 1);
                }
                field
            }
            // A header such as "There is 1 interface on the system:" has no
            // value; never let one start a block or shift the field order.
            None if value.is_empty() && position == 0 => continue,
            // Unknown (localized) label: trust the documented field order.
            None => {
                let field = LAYOUT.get(position).copied().unwrap_or(Field::Ignored);
                position += 1;
                field
            }
        };

        if field == Field::Name {
            if value.is_empty() {
                continue;
            }
            if !current.interface.is_empty() {
                infos.push(std::mem::take(&mut current));
            }
            current = WifiInfo {
                interface: value.to_string(),
                ..WifiInfo::default()
            };
            position = 1;
            continue;
        }

        apply_field(&mut current, field, value);
    }

    if !current.interface.is_empty() {
        infos.push(current);
    }

    // A populated SSID is the locale-independent sign of an associated
    // interface; `state` is localized and cannot be compared to "connected".
    let mut chosen = infos
        .iter()
        .find(|info| info.ssid.is_some())
        .or_else(|| infos.first())?
        .clone();

    // Windows reports signal quality as 0-100%. The dBm value is only an
    // approximation (vendors map quality to RSSI differently), not a measurement.
    chosen.rssi_dbm_approx = chosen
        .signal_percent
        .map(|percent| ((f64::from(percent) / 2.0) - 100.0).round() as i32);

    Some(chosen)
}

/// A field of `netsh wlan show interfaces` output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Ignored,
    State,
    Ssid,
    Bssid,
    RadioType,
    Authentication,
    Channel,
    ReceiveRate,
    TransmitRate,
    Signal,
}

/// Field order used by `netsh wlan show interfaces`. Locales translate the
/// labels but keep the order, so unknown labels can still be placed.
const LAYOUT: [Field; 16] = [
    Field::Name,
    Field::Ignored, // Description
    Field::Ignored, // GUID
    Field::Ignored, // Physical address
    Field::State,
    Field::Ssid,
    Field::Bssid,
    Field::Ignored, // Network type
    Field::RadioType,
    Field::Authentication,
    Field::Ignored, // Cipher
    Field::Ignored, // Connection mode
    Field::Channel,
    Field::ReceiveRate,
    Field::TransmitRate,
    Field::Signal,
];

fn field_for_label(label: &str) -> Option<Field> {
    let label = strip_unit(label);
    if label.eq_ignore_ascii_case("name") || label == "名称" {
        Some(Field::Name)
    } else if label.eq_ignore_ascii_case("ssid") {
        Some(Field::Ssid)
    } else if label.eq_ignore_ascii_case("bssid") {
        Some(Field::Bssid)
    } else if label.eq_ignore_ascii_case("state") || label == "状态" {
        Some(Field::State)
    } else if label.eq_ignore_ascii_case("radio type") || label == "无线电类型" {
        Some(Field::RadioType)
    } else if label.eq_ignore_ascii_case("authentication") || label == "身份验证" {
        Some(Field::Authentication)
    } else if label.eq_ignore_ascii_case("channel") || label == "信道" {
        Some(Field::Channel)
    } else if label.eq_ignore_ascii_case("receive rate") || label == "接收速率" {
        Some(Field::ReceiveRate)
    } else if label.eq_ignore_ascii_case("transmit rate")
        || label == "发送速率"
        || label == "传输速率"
    {
        Some(Field::TransmitRate)
    } else if label.eq_ignore_ascii_case("signal") || label == "信号" {
        Some(Field::Signal)
    } else {
        None
    }
}

/// Drop a trailing unit annotation such as `(Mbps)` or `（Mbps）`.
fn strip_unit(label: &str) -> &str {
    let label = label.trim();
    let head = label.strip_suffix(')').or_else(|| label.strip_suffix('）'));
    match head {
        Some(head) => match head.rfind(['(', '（']) {
            Some(open) => head[..open].trim(),
            None => label,
        },
        None => label,
    }
}

/// Split a field line at its first ASCII or full-width colon.
fn split_label(line: &str) -> Option<(&str, &str)> {
    line.split_once(':').or_else(|| line.split_once('：'))
}

fn apply_field(info: &mut WifiInfo, field: Field, value: &str) {
    match field {
        Field::Name | Field::Ignored => {}
        Field::State => {
            if !value.is_empty() {
                info.state = value.to_string();
            }
        }
        Field::Ssid => info.ssid = non_empty(value),
        Field::Bssid => info.bssid = non_empty(value),
        Field::RadioType => info.radio_type = non_empty(value),
        Field::Authentication => info.authentication = non_empty(value),
        Field::Channel => info.channel = value.parse::<u32>().ok(),
        Field::ReceiveRate => info.receive_mbps = parse_rate(value),
        Field::TransmitRate => info.transmit_mbps = parse_rate(value),
        Field::Signal => info.signal_percent = parse_percent(value),
    }
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn parse_percent(value: &str) -> Option<u8> {
    let cleaned = value.trim().trim_end_matches('%').trim();
    cleaned.parse::<u8>().ok().filter(|percent| *percent <= 100)
}

fn parse_rate(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connected_interface() {
        let text = r#"There is 1 interface on the system:

    Name                   : Wi-Fi
    Description            : Intel(R) Wi-Fi 6 AX200 160MHz
    GUID                   : 01234567-89ab-cdef-0123-456789abcdef
    Physical address       : a1:b2:c3:d4:e5:f6
    State                  : connected
    SSID                   : HomeNetwork
    BSSID                  : 11:22:33:44:55:66
    Network type           : Infrastructure
    Radio type             : 802.11ax
    Authentication         : WPA2-Personal
    Cipher                 : CCMP
    Connection mode        : Auto Connect
    Channel                : 36
    Receive rate           : 866 Mbps
    Transmit rate          : 866 Mbps
    Signal                 : 87%
    Profile                : HomeNetwork
"#;

        let info = parse_netsh_wlan(text).expect("connected interface");
        assert_eq!(info.interface, "Wi-Fi");
        assert_eq!(info.state, "connected");
        assert_eq!(info.ssid.as_deref(), Some("HomeNetwork"));
        assert_eq!(info.bssid.as_deref(), Some("11:22:33:44:55:66"));
        assert_eq!(info.radio_type.as_deref(), Some("802.11ax"));
        assert_eq!(info.authentication.as_deref(), Some("WPA2-Personal"));
        assert_eq!(info.channel, Some(36));
        assert_eq!(info.receive_mbps, Some(866));
        assert_eq!(info.transmit_mbps, Some(866));
        assert_eq!(info.signal_percent, Some(87));
        // 87 / 2 - 100 = -56.5 dBm, rounded away from zero.
        assert_eq!(info.rssi_dbm_approx, Some(-57));
    }

    #[test]
    fn parses_disconnected_interface_with_blank_values() {
        let text = r#"There is 1 interface on the system:

    Name                   : Wi-Fi
    Description            : Intel(R) Wi-Fi 6 AX200 160MHz
    Physical address       : a1:b2:c3:d4:e5:f6
    State                  : disconnected
    SSID                   : 
    BSSID                  : 
    Network type           : 
    Radio type             : 
    Authentication         : 
    Cipher                 : 
    Connection mode        : Auto Connect
    Channel                : 
    Receive rate (Mbps)    : 
    Transmit rate (Mbps)   : 
    Signal                 : 
    Profile                : 
"#;

        let info = parse_netsh_wlan(text).expect("disconnected interface");
        assert_eq!(info.interface, "Wi-Fi");
        assert_eq!(info.state, "disconnected");
        assert_eq!(info.ssid, None);
        assert_eq!(info.bssid, None);
        assert_eq!(info.radio_type, None);
        assert_eq!(info.authentication, None);
        assert_eq!(info.channel, None);
        assert_eq!(info.receive_mbps, None);
        assert_eq!(info.transmit_mbps, None);
        assert_eq!(info.signal_percent, None);
        assert_eq!(info.rssi_dbm_approx, None);
    }

    #[test]
    fn returns_none_without_recognizable_interface() {
        assert!(parse_netsh_wlan("").is_none());
        assert!(parse_netsh_wlan("There are no interfaces on the system.\r\n").is_none());
        assert!(parse_netsh_wlan("The WLAN service is not started.\r\n").is_none());
    }

    #[test]
    fn parses_localized_chinese_labels() {
        let text = r#"系统上有 1 个接口:

    名称                   : WLAN
    描述                   : Intel(R) Wi-Fi 6 AX200 160MHz
    GUID                   : 01234567-89ab-cdef-0123-456789abcdef
    物理地址               : a1:b2:c3:d4:e5:f6
    状态                   : 已连接
    SSID                   : 家庭网络
    BSSID                  : 11:22:33:44:55:66
    网络类型               : 结构
    无线电类型             : 802.11ax
    身份验证               : WPA2-个人
    密码                   : CCMP
    连接模式               : 自动连接
    信道                   : 36
    接收速率(Mbps)         : 866
    发送速率(Mbps)         : 866
    信号                   : 87%
    配置文件               : 家庭网络
"#;

        let info = parse_netsh_wlan(text).expect("localized interface");
        assert_eq!(info.interface, "WLAN");
        assert_eq!(info.state, "已连接");
        assert_eq!(info.ssid.as_deref(), Some("家庭网络"));
        assert_eq!(info.bssid.as_deref(), Some("11:22:33:44:55:66"));
        assert_eq!(info.radio_type.as_deref(), Some("802.11ax"));
        assert_eq!(info.authentication.as_deref(), Some("WPA2-个人"));
        assert_eq!(info.channel, Some(36));
        assert_eq!(info.receive_mbps, Some(866));
        assert_eq!(info.transmit_mbps, Some(866));
        assert_eq!(info.signal_percent, Some(87));
        assert_eq!(info.rssi_dbm_approx, Some(-57));
    }

    #[test]
    fn matches_english_labels_case_insensitively() {
        let text = "    NAME : Wi-Fi\n    STATE : connected\n    SIGNAL : 80%\n";
        let info = parse_netsh_wlan(text).expect("interface");
        assert_eq!(info.interface, "Wi-Fi");
        assert_eq!(info.state, "connected");
        assert_eq!(info.signal_percent, Some(80));
    }

    #[test]
    fn splits_labels_on_full_width_colon() {
        let text = "    名称： WLAN\n    状态： 已连接\n    信号： 87%\n";
        let info = parse_netsh_wlan(text).expect("interface");
        assert_eq!(info.interface, "WLAN");
        assert_eq!(info.state, "已连接");
        assert_eq!(info.signal_percent, Some(87));
    }

    #[test]
    fn falls_back_to_positional_fields_for_unknown_labels() {
        let text = r#"Es gibt 1 Schnittstelle im System:

    Name                   : Wi-Fi
    Beschreibung           : Intel(R) Wi-Fi 6 AX200
    GUID                   : 01234567-89ab-cdef-0123-456789abcdef
    Physische Adresse      : a1:b2:c3:d4:e5:f6
    Zustand                : verbunden
    SSID                   : HomeNetwork
    BSSID                  : 11:22:33:44:55:66
    Netzwerktyp            : Infrastruktur
    Funktyp                : 802.11ax
    Authentifizierung      : WPA2-Personal
    Verschlüsselung        : CCMP
    Verbindungsmodus       : Automatisch
    Kanal                  : 36
    Empfangsrate (Mbps)    : 866
    Übertragungsrate (Mbps): 866
    Signal                 : 87%
"#;

        let info = parse_netsh_wlan(text).expect("interface");
        assert_eq!(info.interface, "Wi-Fi");
        assert_eq!(info.state, "verbunden");
        assert_eq!(info.ssid.as_deref(), Some("HomeNetwork"));
        assert_eq!(info.radio_type.as_deref(), Some("802.11ax"));
        assert_eq!(info.authentication.as_deref(), Some("WPA2-Personal"));
        assert_eq!(info.channel, Some(36));
        assert_eq!(info.receive_mbps, Some(866));
        assert_eq!(info.transmit_mbps, Some(866));
        assert_eq!(info.signal_percent, Some(87));
    }

    #[test]
    fn selects_interface_with_ssid_in_localized_output() {
        let text = r#"系统上有 2 个接口:

    名称                   : 蓝牙网络连接
    状态                   : 已断开
    SSID                   : 
    信号                   : 

    名称                   : WLAN
    状态                   : 已连接
    SSID                   : 家庭网络
    信号                   : 87%
"#;

        let info = parse_netsh_wlan(text).expect("an interface");
        assert_eq!(info.interface, "WLAN");
        assert_eq!(info.ssid.as_deref(), Some("家庭网络"));
        assert_eq!(info.signal_percent, Some(87));
    }

    #[test]
    fn ignores_malformed_numbers() {
        let text = "    Name : Wi-Fi\r\n    State : connected\r\n    Signal : abc%\r\n    Channel : ??\r\n    Receive rate (Mbps) : -- Mbps\r\n    Transmit rate (Mbps) : n/a\r\n";
        let info = parse_netsh_wlan(text).expect("interface");
        assert_eq!(info.signal_percent, None);
        assert_eq!(info.rssi_dbm_approx, None);
        assert_eq!(info.channel, None);
        assert_eq!(info.receive_mbps, None);
        assert_eq!(info.transmit_mbps, None);
    }

    #[test]
    fn prefers_interface_with_ssid_when_several_are_listed() {
        let text = r#"There are 2 interfaces on the system:

    Name                   : Wi-Fi 2
    State                  : disconnected
    SSID                   : 
    Signal                 : 

    Name                   : Wi-Fi
    State                  : connected
    SSID                   : HomeNetwork
    Signal                 : 90%
"#;

        let info = parse_netsh_wlan(text).expect("an interface");
        assert_eq!(info.interface, "Wi-Fi");
        assert_eq!(info.ssid.as_deref(), Some("HomeNetwork"));
        assert_eq!(info.signal_percent, Some(90));
        assert_eq!(info.rssi_dbm_approx, Some(-55));
    }
}
