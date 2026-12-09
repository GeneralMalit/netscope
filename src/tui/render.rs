use std::fmt;

use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Sparkline, Wrap},
    Frame,
};

use crate::tui::app::App;
use crate::types::{Health, Snapshot, WifiInfo};

/// Number of selectable sections, in display order:
/// Interfaces, Traffic, Wi-Fi, DNS, Ping, Traceroute, Throughput, Errors.
pub(crate) const SECTION_COUNT: usize = 8;

/// Rows reserved for one live sparkline block (border, bar, border).
const SPARK_HEIGHT: u16 = 3;

/// Below this size the TUI cannot show a usable layout; render a hint instead.
const MIN_WIDTH: u16 = 40;
const MIN_HEIGHT: u16 = 8;

const LABEL_WIDTH: usize = 12;

/// Shared indentation for per-result error lines (ping, DNS, throughput).
const ERROR_INDENT: &str = "      ";

/// Two borders, a blank spacer, the eight help entries and the footer.
const HELP_MIN_HEIGHT: u16 = 12;

/// Marker used everywhere a collector value is absent.
const MISSING: &str = "unavailable";

const BASE_BG: Color = Color::Black;

const HELP_ENTRIES: [(&str, &str); 8] = [
    ("q / Esc", "quit"),
    ("r", "refresh now"),
    ("Tab", "next section"),
    ("Shift+Tab", "previous section"),
    ("Up / Down", "scroll one line"),
    ("PgUp / PgDn", "scroll faster"),
    ("Home / End", "jump to top / bottom"),
    ("?", "toggle this help"),
];

pub(crate) fn section_title(index: usize) -> &'static str {
    match index {
        0 => "Interfaces",
        1 => "Traffic",
        2 => "Wi-Fi",
        3 => "DNS",
        4 => "Ping",
        5 => "Traceroute",
        6 => "Throughput",
        7 => "Errors",
        _ => "Unknown",
    }
}

/// Build the printable text rows for one section.
///
/// Live sparkline blocks are widgets, not `Line`s, so they are absent here;
/// `render_section` interleaves them from the same `section_items` body while
/// `section_line_count` reports the full row height (charts included) used for
/// scrolling. Always returns at least one line so renderers can never index
/// empty data.
pub(crate) fn section_lines(app: &App, index: usize) -> Vec<Line<'static>> {
    match index {
        1 => text_items(traffic_items(app)),
        4 => text_items(ping_items(app)),
        _ => section_text(app, index),
    }
}

/// Total rows the section body occupies on screen, sparkline blocks included.
pub(crate) fn section_line_count(app: &App, index: usize) -> usize {
    section_items(app, index)
        .iter()
        .map(SectionItem::height)
        .sum()
}

/// One row-block of a section body: a printable line or a live sparkline.
enum SectionItem {
    Text(Line<'static>),
    Chart(SparkChart),
}

/// A live sparkline and the caption shown on its border.
struct SparkChart {
    title: String,
    data: Vec<u64>,
    color: Color,
}

impl SectionItem {
    fn height(&self) -> usize {
        match self {
            Self::Text(_) => 1,
            Self::Chart(_) => usize::from(SPARK_HEIGHT),
        }
    }
}

fn section_items(app: &App, index: usize) -> Vec<SectionItem> {
    match index {
        1 => traffic_items(app),
        4 => ping_items(app),
        _ => section_lines(app, index)
            .into_iter()
            .map(SectionItem::Text)
            .collect(),
    }
}

/// Drop the charts, keeping only the printable rows; never returns nothing.
fn text_items(items: Vec<SectionItem>) -> Vec<Line<'static>> {
    let lines: Vec<Line<'static>> = items
        .into_iter()
        .filter_map(|item| match item {
            SectionItem::Text(line) => Some(line),
            SectionItem::Chart(_) => None,
        })
        .collect();
    if lines.is_empty() {
        vec![Line::styled("", value_style())]
    } else {
        lines
    }
}

fn section_text(app: &App, index: usize) -> Vec<Line<'static>> {
    match index {
        0 | 2 | 3 | 5 | 6 | 7 => {
            let Some(snapshot) = app.snapshot.as_ref() else {
                return waiting_lines();
            };
            match index {
                0 => interface_lines(snapshot),
                2 => wifi_lines(snapshot),
                3 => dns_lines(snapshot),
                5 => trace_lines(snapshot),
                6 => throughput_lines(snapshot),
                _ => error_lines(snapshot),
            }
        }
        _ => vec![Line::styled("Unknown section", value_style())],
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // One base surface for the whole frame: every other widget only paints
    // accents on top, so no cell is left on the terminal's default background.
    frame.render_widget(Block::default().style(base_style()), area);

    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let message = Paragraph::new(format!("Need at least {MIN_WIDTH}x{MIN_HEIGHT}"))
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .style(
                Style::default()
                    .bg(BASE_BG)
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_widget(message, area);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, app, chunks[0]);
    render_tabs(frame, app, chunks[1]);
    render_section(frame, app, chunks[2]);
    render_footer(frame, app, chunks[3]);

    if app.help_visible() {
        render_help(frame, area);
    }
}

fn render_header(frame: &mut Frame, app: &App, area: Rect) {
    let index = app.selected.min(SECTION_COUNT - 1);
    let generated = app
        .snapshot
        .as_ref()
        .map(|snapshot| sanitize(&snapshot.generated_at))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| MISSING.to_string());
    let generated_style = if generated == MISSING {
        header_missing_style()
    } else {
        header_timestamp_style()
    };
    let errors = app
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.errors.len())
        .unwrap_or(0);
    let (status, status_color) = health_label(overall_health(app.snapshot.as_ref()));
    let error_style = Style::default().bg(Color::Blue).fg(if errors == 0 {
        Color::Gray
    } else {
        Color::LightRed
    });

    let title = Line::from(vec![
        Span::styled(" NETSCOPE ", header_badge_style()),
        Span::styled(" ", header_bar()),
        Span::styled(generated, generated_style),
        Span::styled(" | ", header_label_style()),
        Span::styled(
            format!("{}/{} {}", index + 1, SECTION_COUNT, section_title(index)),
            header_accent_style(),
        ),
        Span::styled(" | ", header_label_style()),
        Span::styled(
            status,
            Style::default()
                .bg(Color::Blue)
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" | errors ", header_label_style()),
        Span::styled(errors.to_string(), error_style),
    ]);

    let keys = Line::from(vec![
        Span::styled(" q", header_key_style()),
        Span::styled(" quit   ", header_label_style()),
        Span::styled("r", header_key_style()),
        Span::styled(" refresh   ", header_label_style()),
        Span::styled("Tab", header_key_style()),
        Span::styled(" cycle   ", header_label_style()),
        Span::styled("Up/Down", header_key_style()),
        Span::styled(" scroll   ", header_label_style()),
        Span::styled("?", header_key_style()),
        Span::styled(" help", header_label_style()),
    ]);

    frame.render_widget(Paragraph::new(vec![title, keys]).style(header_bar()), area);
}

fn render_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let selected = app.selected.min(SECTION_COUNT - 1);
    let mut spans = Vec::with_capacity(SECTION_COUNT * 2 + 1);
    spans.push(Span::raw(" "));
    for index in 0..SECTION_COUNT {
        if index > 0 {
            spans.push(Span::styled("|", muted()));
        }
        if index == selected {
            // Textual marker, not only color: selected stays readable on
            // monochrome terminals.
            spans.push(Span::styled(
                format!(" [{}] ", section_title(index)),
                selected_tab_style(),
            ));
        } else {
            spans.push(Span::styled(format!(" {} ", section_title(index)), muted()));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_section(frame: &mut Frame, app: &App, area: Rect) {
    let selected = app.selected.min(SECTION_COUNT - 1);
    let items = section_items(app, selected);
    let inner_width = area.width.saturating_sub(2) as usize;
    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };

    let total: usize = items.iter().map(SectionItem::height).sum();
    let max_offset = total.saturating_sub(usize::from(inner.height));
    let mut skip = usize::from(app.scroll).min(max_offset);

    let border_color = if app.help_visible() {
        Color::LightCyan
    } else {
        Color::Blue
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color).bg(BASE_BG))
        .style(Style::default().bg(BASE_BG))
        .title(Line::from(vec![Span::styled(
            format!(" {} ", section_title(selected)),
            accent_style(),
        )]));
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let bottom = inner.y + inner.height;
    let mut y = inner.y;
    for item in items {
        if y >= bottom {
            break;
        }
        match item {
            SectionItem::Text(line) => {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                // Clip per logical line: Paragraph wrap stays off, so the row
                // counts used for scrolling stay exact.
                let line = clip_line(line, inner_width);
                let rect = Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                };
                frame.render_widget(
                    Paragraph::new(line).style(Style::default().bg(BASE_BG).fg(Color::White)),
                    rect,
                );
                y += 1;
            }
            SectionItem::Chart(chart) => {
                let chart_height = usize::from(SPARK_HEIGHT);
                if skip >= chart_height {
                    skip -= chart_height;
                    continue;
                }
                // A scroll offset can land inside a chart: draw the remaining
                // rows instead of dropping the widget entirely.
                let visible = (chart_height - skip) as u16;
                skip = 0;
                let visible = visible.min(bottom - y);
                if visible > 0 {
                    let rect = Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: visible,
                    };
                    render_chart(frame, &chart, rect);
                    y += visible;
                }
            }
        }
    }
}

fn render_chart(frame: &mut Frame, chart: &SparkChart, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray).bg(BASE_BG))
        .style(Style::default().bg(BASE_BG))
        .title(Line::from(vec![Span::styled(
            format!(" {} ", chart.title),
            muted().add_modifier(Modifier::BOLD),
        )]));

    // Sparkline stops reading at the area width; keep the newest samples in
    // that window instead of the oldest when the history outgrows the chart.
    let chart_width = usize::from(area.width.saturating_sub(2)).max(1);
    let data = if chart.data.len() > chart_width {
        &chart.data[chart.data.len() - chart_width..]
    } else {
        &chart.data[..]
    };

    let sparkline = Sparkline::default()
        .block(block)
        .data(data)
        .style(Style::default().bg(BASE_BG).fg(chart.color));
    frame.render_widget(sparkline, area);
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let message = if app.message.trim().is_empty() {
        "Ready - press r to run diagnostics".to_string()
    } else {
        sanitize(&app.message)
    };
    let available = area.width.saturating_sub(1) as usize;
    let message = truncate_text(&message, available);
    let line = Line::from(vec![Span::styled(format!(" {message}"), muted())]);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(BASE_BG)),
        area,
    );
}

fn render_help(frame: &mut Frame, area: Rect) {
    let max_width = area.width.saturating_sub(2);
    let max_height = area.height.saturating_sub(2);
    if max_width < 24 || max_height < 3 {
        return;
    }
    let width = ((u32::from(area.width) * 3 / 5) as u16)
        .max(46)
        .min(max_width);
    let compact = max_height < HELP_MIN_HEIGHT;
    let height = if compact { max_height } else { HELP_MIN_HEIGHT };
    let height = height.min(max_height);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let mut lines = Vec::with_capacity(HELP_ENTRIES.len() + 2);
    if compact {
        lines.push(Line::from(vec![
            Span::styled(
                "  Resize terminal",
                warn_style().add_modifier(Modifier::BOLD),
            ),
            Span::styled(" - press ? to close", muted()),
        ]));
    } else {
        lines.push(Line::styled("", value_style()));
        for (key, description) in HELP_ENTRIES {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {key:<12}"),
                    Style::default()
                        .bg(BASE_BG)
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(description, value_style()),
            ]));
        }
        lines.push(Line::styled("  Press ? to close", muted()));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::LightCyan).bg(BASE_BG))
        .style(Style::default().bg(BASE_BG))
        .title(Line::from(vec![Span::styled(
            " Help ",
            Style::default()
                .bg(BASE_BG)
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        )]));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(BASE_BG).fg(Color::White)),
        popup,
    );
}

fn waiting_lines() -> Vec<Line<'static>> {
    vec![
        Line::styled(
            "  No snapshot collected yet.",
            warn_style().add_modifier(Modifier::BOLD),
        ),
        Line::styled("", value_style()),
        Line::styled("  Press r to run the network diagnostics.", value_style()),
        Line::styled(
            "  Tab / Shift+Tab move between sections once data exists.",
            value_style(),
        ),
        Line::styled("", value_style()),
        Line::styled(
            "  Tip: `netscope --once` prints a plain-text report.",
            muted(),
        ),
    ]
}

fn interface_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    if snapshot.interfaces.is_empty() {
        return vec![unavailable_line("no interface details reported")];
    }

    let mut lines = Vec::new();
    for (index, interface) in snapshot.interfaces.iter().enumerate() {
        if index > 0 {
            lines.push(Line::styled("", value_style()));
        }
        let name = nonempty(&interface.name);
        let mac = nonempty(&interface.mac);
        let admin = nonempty(&interface.admin_state);
        let oper = nonempty(&interface.oper_state);
        let (speed, speed_style) = match interface.speed_mbps {
            Some(mbps) => (format!("{mbps} Mbps"), muted()),
            None => (format!("speed {MISSING}"), missing_style()),
        };

        lines.push(Line::from(vec![
            Span::styled(format!("  {name}"), bold_for(&name)),
            Span::styled(
                format!("  {mac}"),
                if mac == MISSING {
                    missing_style()
                } else {
                    muted()
                },
            ),
            Span::styled("  admin ", label_style()),
            Span::styled(admin.clone(), state_style(&admin)),
            Span::styled(" / ", muted()),
            Span::styled("oper ", label_style()),
            Span::styled(oper.clone(), state_style(&oper)),
            Span::styled(format!("  {speed}"), speed_style),
        ]));
        lines.push(kv("IPv4", list_or(&interface.ipv4)));
        lines.push(kv("IPv6", list_or(&interface.ipv6)));
        lines.push(kv("Gateway", opt_text(interface.gateway.as_deref())));
        lines.push(kv("DNS servers", list_or(&interface.dns_servers)));
    }
    lines
}

fn wifi_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    let Some(wifi) = &snapshot.wifi else {
        return vec![unavailable_line(
            "no Wi-Fi adapter or wireless service reported",
        )];
    };

    let state = nonempty(&wifi.state);
    let ssid = opt_text(wifi.ssid.as_deref());

    vec![
        kv("Interface", nonempty(&wifi.interface)),
        kv_styled("State", state.clone(), wifi_state_style(&state)),
        kv_styled("SSID", ssid.clone(), bold_for(&ssid)),
        kv("BSSID", opt_text(wifi.bssid.as_deref())),
        signal_line(wifi),
        kv("Radio", opt_text(wifi.radio_type.as_deref())),
        kv("Authentication", opt_text(wifi.authentication.as_deref())),
        kv("Channel", opt_number(&wifi.channel, "")),
        kv("Receive", opt_number(&wifi.receive_mbps, " Mbps")),
        kv("Transmit", opt_number(&wifi.transmit_mbps, " Mbps")),
    ]
}

fn signal_line(wifi: &WifiInfo) -> Line<'static> {
    let (text, style) = match (wifi.signal_percent, wifi.rssi_dbm_approx) {
        (Some(percent), Some(rssi)) => (
            format!("{percent}% (approx {rssi} dBm)"),
            Style::default().bg(BASE_BG).fg(signal_color(percent)),
        ),
        (Some(percent), None) => (
            format!("{percent}%"),
            Style::default().bg(BASE_BG).fg(signal_color(percent)),
        ),
        (None, Some(rssi)) => (
            format!("{MISSING} percent (approx {rssi} dBm)"),
            missing_style(),
        ),
        (None, None) => (MISSING.to_string(), missing_style()),
    };
    Line::from(vec![
        Span::styled(
            format!("  {:<width$}: ", "Signal", width = LABEL_WIDTH),
            label_style(),
        ),
        Span::styled(text, style),
    ])
}

fn dns_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    if snapshot.dns.is_empty() {
        return vec![unavailable_line("no DNS lookups were reported")];
    }

    let mut lines = Vec::new();
    for (index, result) in snapshot.dns.iter().enumerate() {
        if index > 0 {
            lines.push(Line::styled("", value_style()));
        }
        let elapsed_ms = result.elapsed.as_secs_f64() * 1000.0;
        let status = if result.ok {
            Span::styled("ok", good_style())
        } else {
            Span::styled("FAIL", bad_style())
        };
        let server = sanitize(&result.server);
        let name = sanitize(&result.name);
        let mut spans = vec![
            Span::styled(format!("  {:<16}", server), label_style()),
            Span::styled(format!("{:<22}", name), strong_style()),
            Span::styled(format!("{elapsed_ms:>8.1} ms  "), muted()),
            status,
        ];
        if result.ok {
            if result.resolved.is_empty() {
                spans.push(Span::styled("  no addresses returned", missing_style()));
            } else {
                let resolved = result
                    .resolved
                    .iter()
                    .map(|value| sanitize(value))
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                let (text, style) = if resolved.is_empty() {
                    (MISSING.to_string(), missing_style())
                } else {
                    (resolved, value_style())
                };
                spans.push(Span::styled(format!("  {text}"), style));
            }
        }
        lines.push(Line::from(spans));
        if let Some(error) = present(result.error.as_deref()) {
            lines.push(Line::styled(
                format!("{ERROR_INDENT}error: {error}"),
                bad_style(),
            ));
        }
    }
    lines
}

fn ping_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    if snapshot.pings.is_empty() {
        return vec![unavailable_line("no ping results were reported")];
    }

    let mut lines = Vec::new();
    for (index, ping) in snapshot.pings.iter().enumerate() {
        if index > 0 {
            lines.push(Line::styled("", value_style()));
        }
        let target = nonempty(&ping.target);
        let (resolved, resolved_style) = match ping.resolved_ip.as_deref().map(nonempty) {
            Some(ip) if ip != MISSING => (ip, muted()),
            _ => ("unresolved".to_string(), missing_style()),
        };
        let status = if ping.ok {
            Span::styled("ok", good_style())
        } else {
            Span::styled("FAIL", bad_style())
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {target}"), bold_for(&target)),
            Span::styled(format!("  ({resolved})"), resolved_style),
            Span::styled("  ", value_style()),
            status,
        ]));

        let (rtt, rtt_style) = match (ping.min_ms, ping.avg_ms, ping.max_ms) {
            (Some(min), Some(avg), Some(max)) => (
                format!("min/avg/max {min:.1}/{avg:.1}/{max:.1} ms"),
                muted(),
            ),
            _ => (format!("rtt {MISSING}"), missing_style()),
        };
        let (jitter, jitter_style) = match ping.jitter_ms {
            Some(jitter) => (format!("jitter {jitter:.1} ms"), muted()),
            None => (format!("jitter {MISSING}"), missing_style()),
        };
        let loss_style = if ping.loss_percent <= 0.0 {
            good_style()
        } else if ping.loss_percent < 50.0 {
            warn_style()
        } else {
            bad_style()
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    "{}sent {}  received {}  ",
                    ERROR_INDENT, ping.sent, ping.received
                ),
                value_style(),
            ),
            Span::styled(format!("loss {:.1}%  ", ping.loss_percent), loss_style),
            Span::styled(rtt, rtt_style),
            Span::styled("  ", value_style()),
            Span::styled(jitter, jitter_style),
        ]));
        if let Some(error) = present(ping.error.as_deref()) {
            lines.push(Line::styled(
                format!("{ERROR_INDENT}error: {error}"),
                bad_style(),
            ));
        }
    }
    lines
}

fn ping_items(app: &App) -> Vec<SectionItem> {
    // Live sampling wins as soon as at least one series has a sample; until
    // then the snapshot report is the only source of ping detail.
    if app
        .live_pings
        .iter()
        .any(|series| !series.samples.is_empty())
    {
        return live_ping_items(app);
    }
    match app.snapshot.as_ref() {
        Some(snapshot) => ping_lines(snapshot)
            .into_iter()
            .map(SectionItem::Text)
            .collect(),
        None => waiting_lines().into_iter().map(SectionItem::Text).collect(),
    }
}

fn live_ping_items(app: &App) -> Vec<SectionItem> {
    let mut items = Vec::with_capacity(app.live_pings.len() * 3);
    for (index, series) in app.live_pings.iter().enumerate() {
        if index > 0 {
            items.push(SectionItem::Text(Line::styled("", value_style())));
        }
        let target = nonempty(&series.target);
        let (now, now_style) = match series.samples.back() {
            Some(Some(ms)) => (format!("{ms:.1} ms"), good_style()),
            Some(None) => ("timeout".to_string(), bad_style()),
            None => (MISSING.to_string(), missing_style()),
        };
        items.push(SectionItem::Text(Line::from(vec![
            Span::styled(format!("  {target}"), bold_for(&target)),
            Span::styled("  live", muted()),
            Span::styled("  now ", label_style()),
            Span::styled(now, now_style),
        ])));

        let (latest, latest_style) = match series.latest() {
            Some(ms) => (format!("latest {ms:.1} ms"), value_style()),
            None => (format!("latest {MISSING}"), missing_style()),
        };
        let (avg, avg_style) = match series.avg_ms() {
            Some(ms) => (format!("avg {ms:.1} ms"), value_style()),
            None => (format!("avg {MISSING}"), missing_style()),
        };
        let loss = series.loss_percent();
        let (loss_text, loss_style) = if series.samples.is_empty() {
            (format!("loss {MISSING}"), missing_style())
        } else {
            (
                format!("loss {loss:.1}% over {} samples", series.samples.len()),
                loss_percent_style(loss),
            )
        };
        items.push(SectionItem::Text(Line::from(vec![
            Span::styled(ERROR_INDENT, value_style()),
            Span::styled(latest, latest_style),
            Span::styled("  ", value_style()),
            Span::styled(avg, avg_style),
            Span::styled("  ", value_style()),
            Span::styled(loss_text, loss_style),
        ])));

        items.push(SectionItem::Chart(SparkChart {
            title: target,
            data: series.spark_data(),
            color: loss_color(loss),
        }));
    }
    items
}

fn traffic_items(app: &App) -> Vec<SectionItem> {
    let traffic = &app.traffic;
    if traffic.down_bps.is_empty() && traffic.up_bps.is_empty() {
        return vec![SectionItem::Text(unavailable_line(
            "live traffic sampling is disabled or has not produced a sample yet",
        ))];
    }

    let down_now = traffic.down_bps.back().copied().unwrap_or(0.0);
    let up_now = traffic.up_bps.back().copied().unwrap_or(0.0);

    vec![
        SectionItem::Text(rate_line("Down now", down_now, good_style())),
        SectionItem::Chart(SparkChart {
            title: "Down".to_string(),
            data: traffic.down_spark(),
            color: Color::LightCyan,
        }),
        SectionItem::Text(rate_line("Up now", up_now, warn_style())),
        SectionItem::Chart(SparkChart {
            title: "Up".to_string(),
            data: traffic.up_spark(),
            color: Color::LightYellow,
        }),
        SectionItem::Text(Line::styled("", value_style())),
        SectionItem::Text(kv(
            "Total recv",
            format_bytes_compact(traffic.total_recv_bytes),
        )),
        SectionItem::Text(kv(
            "Total sent",
            format_bytes_compact(traffic.total_sent_bytes),
        )),
    ]
}

fn rate_line(label: &str, bps: f64, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("  {:<width$}: ", label, width = LABEL_WIDTH),
            label_style(),
        ),
        Span::styled(format_rate(bps), style.add_modifier(Modifier::BOLD)),
    ])
}

fn loss_percent_style(loss_percent: f64) -> Style {
    if loss_percent <= 0.0 {
        good_style()
    } else if loss_percent < 50.0 {
        warn_style()
    } else {
        bad_style()
    }
}

fn loss_color(loss_percent: f64) -> Color {
    if loss_percent <= 0.0 {
        Color::LightGreen
    } else if loss_percent < 50.0 {
        Color::LightYellow
    } else {
        Color::LightRed
    }
}

fn trace_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    if snapshot.traces.is_empty() {
        return vec![unavailable_line("no traceroute results were reported")];
    }

    let mut lines = Vec::new();
    for (index, (target, hops)) in snapshot.traces.iter().enumerate() {
        if index > 0 {
            lines.push(Line::styled("", value_style()));
        }
        let target = sanitize(target);
        lines.push(Line::from(vec![
            Span::styled(format!("  {target}"), bold_for(&target)),
            Span::styled(format!("  ({} hops)", hops.len()), muted()),
        ]));
        if hops.is_empty() {
            lines.push(Line::styled("    no hops reported", missing_style()));
            continue;
        }
        for hop in hops {
            let probe_spans: Vec<Span<'static>> = if hop.probes.is_empty() {
                vec![Span::styled("*", missing_style())]
            } else {
                let mut spans = Vec::with_capacity(hop.probes.len() * 2);
                for (probe_index, probe) in hop.probes.iter().enumerate() {
                    if probe_index > 0 {
                        spans.push(Span::styled("  ", muted()));
                    }
                    match probe {
                        Some(ms) => {
                            spans.push(Span::styled(format!("{ms:>6.1} ms"), value_style()))
                        }
                        None => spans.push(Span::styled(format!("{:>9}", "*"), missing_style())),
                    }
                }
                spans
            };
            let mut spans = vec![Span::styled(format!("  {:<3}  ", hop.hop), label_style())];
            spans.extend(probe_spans);
            spans.push(match present(hop.address.as_deref()) {
                Some(address) => Span::styled(format!("  {address}"), value_style()),
                None => Span::styled("  <no response>", missing_style()),
            });
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn throughput_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    let Some(result) = &snapshot.throughput else {
        return vec![unavailable_line("throughput check disabled or did not run")];
    };

    let rate_style = if result.ok {
        good_style().add_modifier(Modifier::BOLD)
    } else {
        bad_style().add_modifier(Modifier::BOLD)
    };
    let mut lines = vec![
        kv("URL", nonempty(&result.url)),
        kv("Payload", format_bytes(result.bytes)),
        kv("Elapsed", format!("{:.2} s", result.elapsed.as_secs_f64())),
        kv_styled("Rate", format!("{:.2} Mbps", result.mbps), rate_style),
        kv_styled(
            "Result",
            if result.ok {
                "ok".to_string()
            } else {
                "FAILED".to_string()
            },
            if result.ok { good_style() } else { bad_style() },
        ),
    ];
    if let Some(error) = present(result.error.as_deref()) {
        lines.push(Line::styled(
            format!("{ERROR_INDENT}error: {error}"),
            bad_style(),
        ));
    }
    lines
}

fn error_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    if snapshot.errors.is_empty() {
        return vec![Line::styled(
            "  none - all collectors completed without reported errors",
            good_style(),
        )];
    }
    let index_width = snapshot.errors.len().to_string().len().max(2);
    snapshot
        .errors
        .iter()
        .enumerate()
        .map(|(index, error)| {
            Line::from(vec![
                Span::styled(
                    format!("  {:>width$}. ", index + 1, width = index_width),
                    label_style(),
                ),
                Span::styled(sanitize(error), bad_style()),
            ])
        })
        .collect()
}

fn overall_health(snapshot: Option<&Snapshot>) -> Health {
    let Some(snapshot) = snapshot else {
        return Health::Unknown;
    };

    let has_probes = !snapshot.dns.is_empty()
        || !snapshot.pings.is_empty()
        || !snapshot.traces.is_empty()
        || snapshot.throughput.is_some();
    let has_data = !snapshot.interfaces.is_empty() || snapshot.wifi.is_some() || has_probes;
    if !has_data {
        return if snapshot.errors.is_empty() {
            Health::Unknown
        } else {
            Health::Warn
        };
    }

    let mut worst = Health::Good;

    if let Some(wifi) = &snapshot.wifi {
        let state = wifi.state.to_ascii_lowercase();
        if state.contains("disconnected")
            || state.contains("not connected")
            || state.contains("down")
        {
            worst = worse(worst, Health::Bad);
        }
    }

    for interface in &snapshot.interfaces {
        let oper = interface.oper_state.to_ascii_lowercase();
        if oper.contains("down") || oper.contains("disconnected") {
            worst = worse(worst, Health::Warn);
        }
    }

    for ping in &snapshot.pings {
        let state = if !ping.ok || ping.loss_percent >= 50.0 {
            Health::Bad
        } else if ping.loss_percent > 0.0 || ping.jitter_ms.unwrap_or(0.0) > 60.0 {
            Health::Warn
        } else {
            Health::Good
        };
        worst = worse(worst, state);
    }

    if !snapshot.dns.is_empty() {
        let failed = snapshot.dns.iter().filter(|result| !result.ok).count();
        if failed == snapshot.dns.len() {
            worst = worse(worst, Health::Bad);
        } else if failed > 0 {
            worst = worse(worst, Health::Warn);
        }
    }

    if let Some(throughput) = &snapshot.throughput {
        if !throughput.ok {
            worst = worse(worst, Health::Bad);
        }
    }

    if !snapshot.errors.is_empty() {
        worst = worse(worst, Health::Warn);
    }

    // Interface/admin data alone proves nothing about the network path.
    let interfaces_only = !snapshot.interfaces.is_empty() && snapshot.wifi.is_none() && !has_probes;
    if worst == Health::Good && interfaces_only {
        return Health::Unknown;
    }
    worst
}

fn severity(health: Health) -> u8 {
    match health {
        Health::Unknown => 0,
        Health::Good => 1,
        Health::Warn => 2,
        Health::Bad => 3,
    }
}

fn worse(current: Health, candidate: Health) -> Health {
    if severity(candidate) > severity(current) {
        candidate
    } else {
        current
    }
}

fn health_label(health: Health) -> (&'static str, Color) {
    match health {
        Health::Good => ("GOOD", Color::LightGreen),
        Health::Warn => ("WARN", Color::LightYellow),
        Health::Bad => ("BAD", Color::LightRed),
        Health::Unknown => ("UNKNOWN", Color::Gray),
    }
}

fn signal_color(percent: u8) -> Color {
    if percent >= 70 {
        Color::LightGreen
    } else if percent >= 40 {
        Color::LightYellow
    } else {
        Color::LightRed
    }
}

/// Style for a link state value: up/connected good, down/disconnected bad,
/// enabled neutral, anything else keeps the body default.
fn state_style(value: &str) -> Style {
    if value == MISSING {
        return missing_style();
    }
    let lower = value.to_ascii_lowercase();
    if lower.contains("down") || lower.contains("disconnected") {
        bad_style()
    } else if lower.contains("up") || lower.contains("connected") {
        good_style()
    } else if lower.contains("enabled") {
        neutral_style()
    } else {
        Style::default()
    }
}

fn wifi_state_style(state: &str) -> Style {
    if state == MISSING {
        return missing_style();
    }
    let lower = state.to_ascii_lowercase();
    if lower.contains("disconnected") {
        bad_style()
    } else if lower.contains("connected") {
        good_style()
    } else {
        neutral_style()
    }
}

fn kv(label: &str, value: impl Into<String>) -> Line<'static> {
    kv_styled(label, value.into(), value_style())
}

fn kv_styled(label: &str, value: String, style: Style) -> Line<'static> {
    let value = sanitize(&value);
    let style = if value == MISSING {
        missing_style()
    } else {
        style
    };
    Line::from(vec![
        Span::styled(
            format!("  {:<width$}: ", label, width = LABEL_WIDTH),
            label_style(),
        ),
        Span::styled(value, style),
    ])
}

fn unavailable_line(reason: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {MISSING}"), missing_style()),
        Span::styled(format!(" - {reason}"), muted()),
    ])
}

fn present(value: Option<&str>) -> Option<String> {
    value.map(sanitize).filter(|value| !value.is_empty())
}

fn nonempty(value: &str) -> String {
    let cleaned = sanitize(value);
    if cleaned.is_empty() {
        MISSING.to_string()
    } else {
        cleaned
    }
}

fn opt_text(value: Option<&str>) -> String {
    present(value).unwrap_or_else(|| MISSING.to_string())
}

fn list_or(items: &[String]) -> String {
    let joined = items
        .iter()
        .map(|item| sanitize(item))
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        MISSING.to_string()
    } else {
        joined
    }
}

fn opt_number<T: fmt::Display>(value: &Option<T>, suffix: &str) -> String {
    match value {
        Some(number) => format!("{number}{suffix}"),
        None => MISSING.to_string(),
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!(
            "{:.2} MiB ({bytes} bytes)",
            bytes as f64 / (1024.0 * 1024.0)
        )
    } else if bytes >= 1024 {
        format!("{:.1} KiB ({bytes} bytes)", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

/// Byte count without the raw total, for the live traffic totals rows.
fn format_bytes_compact(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Live throughput with decimal units, matching `LiveTraffic::*_spark` scaling
/// (values are bits per second).
fn format_rate(bps: f64) -> String {
    let bps = if bps.is_finite() { bps.max(0.0) } else { 0.0 };
    if bps >= 1_000_000.0 {
        format!("{:.2} MB/s", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.1} KB/s", bps / 1_000.0)
    } else {
        format!("{bps:.0} B/s")
    }
}

/// Strip ANSI escapes and control characters from collector-provided text and
/// collapse any resulting runs of whitespace (newlines, tabs) to single
/// spaces, so a hostile interface name or error can never move the cursor.
fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                if chars.peek().copied() == Some('[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
            }
            ch if ch.is_control() => {
                if matches!(ch, '\n' | '\r' | '\t') {
                    out.push(' ');
                }
            }
            ch => out.push(ch),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate one logical line to `width` display cells, marking the cut with a
/// trailing ellipsis. Span styles are preserved so the palette survives.
fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    if line.width() <= width {
        return line;
    }

    let budget = width.saturating_sub(1);
    let line_style = line.style;
    let alignment = line.alignment;
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    let mut used = 0;
    let mut last_style = Style::default();
    for span in line.spans {
        if used >= budget {
            break;
        }
        last_style = span.style;
        let mut content = String::new();
        for ch in span.content.chars() {
            if used >= budget {
                break;
            }
            content.push(ch);
            used += 1;
        }
        if !content.is_empty() {
            spans.push(Span::styled(content, span.style));
        }
    }
    spans.push(Span::styled("…", last_style));

    let mut clipped = Line::from(spans);
    clipped.style = line_style;
    clipped.alignment = alignment;
    clipped
}

fn truncate_text(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn base_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::White)
}

fn value_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::White)
}

fn strong_style() -> Style {
    value_style().add_modifier(Modifier::BOLD)
}

fn label_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::LightBlue)
}

fn accent_style() -> Style {
    Style::default()
        .bg(BASE_BG)
        .fg(Color::LightCyan)
        .add_modifier(Modifier::BOLD)
}

fn selected_tab_style() -> Style {
    Style::default()
        .bg(Color::LightCyan)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD)
}

fn neutral_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::Gray)
}

fn good_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::LightGreen)
}

fn warn_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::LightYellow)
}

fn bad_style() -> Style {
    Style::default().bg(BASE_BG).fg(Color::LightRed)
}

fn muted() -> Style {
    Style::default().bg(BASE_BG).fg(Color::Gray)
}

fn missing_style() -> Style {
    Style::default()
        .bg(BASE_BG)
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC)
}

fn bold_for(value: &str) -> Style {
    if value == MISSING {
        missing_style()
    } else {
        strong_style()
    }
}

fn header_bar() -> Style {
    Style::default().bg(Color::Blue).fg(Color::White)
}

fn header_badge_style() -> Style {
    Style::default()
        .bg(Color::LightCyan)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD)
}

fn header_timestamp_style() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::White)
        .add_modifier(Modifier::BOLD)
}

fn header_missing_style() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC)
}

fn header_accent_style() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::LightCyan)
        .add_modifier(Modifier::BOLD)
}

fn header_label_style() -> Style {
    Style::default().bg(Color::Blue).fg(Color::Gray)
}

fn header_key_style() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::White)
        .add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::types::{
        DnsResult, InterfaceInfo, PingResult, ThroughputResult, TraceHop, WifiInfo,
    };
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};
    use std::time::Duration;

    fn sample_snapshot() -> Snapshot {
        Snapshot {
            generated_at: "2026-12-09 12:00:00".to_string(),
            interfaces: vec![InterfaceInfo {
                name: "Ethernet".to_string(),
                mac: "AA-BB-CC-DD-EE-FF".to_string(),
                ipv4: vec!["192.168.1.10".to_string()],
                ipv6: vec!["fe80::1".to_string()],
                gateway: Some("192.168.1.1".to_string()),
                dns_servers: vec!["1.1.1.1".to_string()],
                admin_state: "up".to_string(),
                oper_state: "connected".to_string(),
                speed_mbps: Some(1000),
            }],
            wifi: Some(WifiInfo {
                interface: "Wi-Fi".to_string(),
                ssid: Some("HomeNet".to_string()),
                bssid: Some("11:22:33:44:55:66".to_string()),
                state: "connected".to_string(),
                signal_percent: Some(82),
                rssi_dbm_approx: Some(-52),
                radio_type: Some("802.11ac".to_string()),
                authentication: Some("WPA2-Personal".to_string()),
                channel: Some(36),
                receive_mbps: Some(866),
                transmit_mbps: Some(433),
            }),
            dns: vec![DnsResult {
                server: "1.1.1.1".to_string(),
                name: "cloudflare.com".to_string(),
                resolved: vec!["104.16.132.229".to_string()],
                elapsed: Duration::from_millis(12),
                ok: true,
                error: None,
            }],
            pings: vec![PingResult {
                target: "1.1.1.1".to_string(),
                resolved_ip: Some("1.1.1.1".to_string()),
                sent: 4,
                received: 4,
                loss_percent: 0.0,
                min_ms: Some(10.0),
                avg_ms: Some(11.0),
                max_ms: Some(12.0),
                jitter_ms: Some(0.8),
                ok: true,
                error: None,
            }],
            traces: vec![(
                "1.1.1.1".to_string(),
                vec![
                    TraceHop {
                        hop: 1,
                        probes: vec![Some(1.1), None, Some(1.3)],
                        address: Some("192.168.1.1".to_string()),
                    },
                    TraceHop {
                        hop: 2,
                        probes: vec![None, None, None],
                        address: None,
                    },
                ],
            )],
            throughput: Some(ThroughputResult {
                url: "https://speed.cloudflare.com/__down?bytes=5242880".to_string(),
                bytes: 5_242_880,
                elapsed: Duration::from_millis(900),
                mbps: 46.6,
                ok: true,
                error: None,
            }),
            errors: vec!["DNS lookup for google.com timed out".to_string()],
        }
    }

    fn dns_result(ok: bool) -> DnsResult {
        DnsResult {
            server: "1.1.1.1".to_string(),
            name: "example.com".to_string(),
            resolved: if ok {
                vec!["93.184.216.34".to_string()]
            } else {
                Vec::new()
            },
            elapsed: Duration::from_millis(10),
            ok,
            error: if ok {
                None
            } else {
                Some("timed out".to_string())
            },
        }
    }

    fn interface_with_oper(oper: &str) -> InterfaceInfo {
        InterfaceInfo {
            name: "Ethernet".to_string(),
            mac: "AA-BB-CC-DD-EE-FF".to_string(),
            admin_state: "enabled".to_string(),
            oper_state: oper.to_string(),
            ..InterfaceInfo::default()
        }
    }

    fn lines_text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render_to_buffer(app: &App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| render(frame, app))
            .expect("frame rendering must not fail");
        terminal.backend().buffer().clone()
    }

    fn draw(app: &App, width: u16, height: u16) {
        let _ = render_to_buffer(app, width, height);
    }

    fn app_with_snapshot(snapshot: Snapshot) -> App {
        let mut app = App::new(Config::default());
        app.snapshot = Some(snapshot);
        app
    }

    fn row_text(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| {
                buffer
                    .cell((x, y))
                    .map(|cell| cell.symbol().to_string())
                    .unwrap_or_else(|| " ".to_string())
            })
            .collect()
    }

    fn screen_text(buffer: &Buffer) -> String {
        (0..buffer.area.height)
            .map(|y| row_text(buffer, y))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn section_titles_are_in_contract_order() {
        assert_eq!(SECTION_COUNT, 8);
        assert_eq!(section_title(0), "Interfaces");
        assert_eq!(section_title(1), "Traffic");
        assert_eq!(section_title(2), "Wi-Fi");
        assert_eq!(section_title(3), "DNS");
        assert_eq!(section_title(4), "Ping");
        assert_eq!(section_title(5), "Traceroute");
        assert_eq!(section_title(6), "Throughput");
        assert_eq!(section_title(7), "Errors");
    }

    #[test]
    fn empty_sections_explain_missing_data() {
        let app = app_with_snapshot(Snapshot::default());
        let interfaces = lines_text(&section_lines(&app, 0));
        assert!(interfaces.contains("unavailable"));

        let traffic = lines_text(&section_lines(&app, 1));
        assert!(traffic.contains("unavailable"));

        let wifi = lines_text(&section_lines(&app, 2));
        assert!(wifi.contains("unavailable"));

        for index in [3, 4, 5, 6] {
            let text = lines_text(&section_lines(&app, index));
            assert!(
                text.contains("unavailable"),
                "section {index} should say unavailable, got: {text}"
            );
        }

        let errors = lines_text(&section_lines(&app, 7));
        assert!(errors.contains("none"));
    }

    #[test]
    fn missing_snapshot_shows_waiting_hint() {
        let app = App::new(Config::default());
        for index in 0..SECTION_COUNT {
            let lines = section_lines(&app, index);
            assert!(!lines.is_empty());
            let text = lines_text(&lines);
            if index == 1 {
                // Traffic never depends on a snapshot; it reports its own gap.
                assert!(text.contains(MISSING), "traffic: {text:?}");
            } else {
                assert!(
                    text.contains("No snapshot collected yet"),
                    "section {index}: {text:?}"
                );
            }
        }
        assert!(section_line_count(&app, 0) >= 1);
    }

    #[test]
    fn populated_snapshot_renders_key_values() {
        let app = app_with_snapshot(sample_snapshot());

        let interfaces = lines_text(&section_lines(&app, 0));
        assert!(interfaces.contains("Ethernet"));
        assert!(interfaces.contains("192.168.1.10"));
        assert!(interfaces.contains("1000 Mbps"));

        let wifi = lines_text(&section_lines(&app, 2));
        assert!(wifi.contains("HomeNet"));
        assert!(wifi.contains("82%"));

        let dns = lines_text(&section_lines(&app, 3));
        assert!(dns.contains("cloudflare.com"));
        assert!(dns.contains("104.16.132.229"));

        let ping = lines_text(&section_lines(&app, 4));
        assert!(ping.contains("min/avg/max 10.0/11.0/12.0 ms"));
        assert!(ping.contains("loss 0.0%"));

        let trace = lines_text(&section_lines(&app, 5));
        assert!(trace.contains("192.168.1.1"));
        assert!(trace.contains("<no response>"));

        let throughput = lines_text(&section_lines(&app, 6));
        assert!(throughput.contains("46.60 Mbps"));
        assert!(throughput.contains("MiB"));

        let errors = lines_text(&section_lines(&app, 7));
        assert!(errors.contains("DNS lookup for google.com timed out"));
    }

    #[test]
    fn failing_results_render_error_text() {
        let snapshot = Snapshot {
            pings: vec![PingResult {
                target: "8.8.8.8".to_string(),
                resolved_ip: None,
                sent: 4,
                received: 0,
                loss_percent: 100.0,
                min_ms: None,
                avg_ms: None,
                max_ms: None,
                jitter_ms: None,
                ok: false,
                error: Some("100% packet loss".to_string()),
            }],
            dns: vec![DnsResult {
                server: "1.1.1.1".to_string(),
                name: "google.com".to_string(),
                resolved: Vec::new(),
                elapsed: Duration::from_secs(2),
                ok: false,
                error: Some("timed out".to_string()),
            }],
            throughput: Some(ThroughputResult {
                url: "https://example.test/file".to_string(),
                bytes: 0,
                elapsed: Duration::from_secs(0),
                mbps: 0.0,
                ok: false,
                error: Some("connection reset".to_string()),
            }),
            ..Snapshot::default()
        };
        let app = app_with_snapshot(snapshot);

        let ping = lines_text(&section_lines(&app, 4));
        assert!(ping.contains("FAIL"));
        assert!(ping.contains("100.0%"));
        assert!(ping.contains("error: 100% packet loss"));

        let dns = lines_text(&section_lines(&app, 3));
        assert!(dns.contains("FAIL"));
        assert!(dns.contains("error: timed out"));

        let throughput = lines_text(&section_lines(&app, 6));
        assert!(throughput.contains("FAILED"));
        assert!(throughput.contains("error: connection reset"));
    }

    #[test]
    fn render_never_panics_on_empty_snapshot() {
        let app = App::new(Config::default());
        draw(&app, 100, 30);
    }

    #[test]
    fn render_never_panics_with_bad_selection_and_scroll() {
        let mut app = App::new(Config::default());
        app.snapshot = Some(sample_snapshot());
        app.selected = 99;
        app.scroll = u16::MAX;
        draw(&app, 100, 30);
    }

    #[test]
    fn render_never_panics_on_tiny_terminal() {
        let mut app = App::new(Config::default());
        app.snapshot = Some(sample_snapshot());
        draw(&app, 20, 5);
    }

    #[test]
    fn render_never_panics_at_minimum_viable_size() {
        let mut app = App::new(Config::default());
        app.snapshot = Some(sample_snapshot());
        draw(&app, MIN_WIDTH, MIN_HEIGHT);
    }

    #[test]
    fn render_help_overlay_does_not_panic() {
        let mut app = App::new(Config::default());
        app.snapshot = Some(sample_snapshot());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('?'),
            crossterm::event::KeyModifiers::empty(),
        ));
        let buffer = render_to_buffer(&app, 80, 24);
        let text = screen_text(&buffer);
        assert!(text.contains(" Help "));
        assert!(text.contains("refresh now"));
        assert!(text.contains("Press ? to close"));
    }

    #[test]
    fn short_terminal_help_shows_resize_hint() {
        let mut app = App::new(Config::default());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('?'),
            crossterm::event::KeyModifiers::empty(),
        ));
        let buffer = render_to_buffer(&app, 80, 10);
        let text = screen_text(&buffer);
        assert!(text.contains("press ? to close"));
        assert!(!text.contains("refresh now"));
    }

    #[test]
    fn header_title_fits_eighty_columns() {
        let mut app = App::new(Config::default());
        app.snapshot = Some(sample_snapshot());
        app.selected = 5; // Longest section title ("Traceroute").
        let buffer = render_to_buffer(&app, 80, 24);
        let title = row_text(&buffer, 0);
        let title = title.trim_end();
        assert!(title.contains("NETSCOPE"));
        assert!(title.contains("2026-12-09 12:00:00"));
        assert!(
            title.chars().count() <= 78,
            "header is {} columns: {title:?}",
            title.chars().count()
        );
    }

    #[test]
    fn tiny_terminal_shows_minimum_size_hint() {
        let app = App::new(Config::default());
        let buffer = render_to_buffer(&app, MIN_WIDTH - 1, 10);
        assert!(screen_text(&buffer).contains("Need at least 40x8"));
    }

    #[test]
    fn selected_tab_is_bracketed() {
        let app = App::new(Config::default());
        let buffer = render_to_buffer(&app, 80, 24);
        let tabs = row_text(&buffer, 2);
        assert!(tabs.contains("[Interfaces]"), "tabs: {tabs:?}");
        assert!(tabs.contains(" DNS "), "tabs: {tabs:?}");
    }

    #[test]
    fn footer_message_is_truncated_with_ellipsis() {
        let mut app = App::new(Config::default());
        app.message = "y".repeat(120);
        let buffer = render_to_buffer(&app, 40, 12);
        let row = row_text(&buffer, 11);
        assert!(row.ends_with('…'), "footer row: {row:?}");
        assert_eq!(row.chars().count(), 40);
    }

    #[test]
    fn body_lines_clip_to_inner_width_with_ellipsis() {
        let mut snapshot = sample_snapshot();
        snapshot.errors = vec!["x".repeat(120)];
        let mut app = App::new(Config::default());
        app.snapshot = Some(snapshot);

        let clipped = clip_line(section_lines(&app, 7).remove(0), 20);
        assert_eq!(clipped.width(), 20);
        assert!(lines_text(&[clipped]).ends_with('…'));

        // Rendering routes body lines through the same clipping at the inner
        // width of the section block (40 columns - 2 borders = 38).
        app.selected = 7;
        let buffer = render_to_buffer(&app, 40, 12);
        let row = row_text(&buffer, 4);
        let inner: String = row.chars().skip(1).take(38).collect();
        assert!(inner.ends_with('…'), "row: {row:?}");
        assert_eq!(inner.chars().count(), 38);
    }

    #[test]
    fn unavailable_values_render_dim_italic() {
        let app = app_with_snapshot(Snapshot::default());
        let lines = section_lines(&app, 0);
        let span = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains(MISSING))
            .expect("missing interface line should say unavailable");
        assert_eq!(span.style.fg, Some(Color::DarkGray));
        assert!(span.style.add_modifier.contains(Modifier::ITALIC));

        let app = app_with_snapshot(Snapshot {
            wifi: Some(WifiInfo::default()),
            ..Snapshot::default()
        });
        let lines = section_lines(&app, 2);
        let missing_spans: Vec<&Span> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.content.contains(MISSING))
            .collect();
        assert!(missing_spans.len() >= 5, "wifi line should show many gaps");
        for span in missing_spans {
            assert_eq!(
                span.style.fg,
                Some(Color::DarkGray),
                "span {:?} must be dim",
                span.content
            );
            assert!(
                span.style.add_modifier.contains(Modifier::ITALIC),
                "span {:?} must be italic",
                span.content
            );
        }
    }

    #[test]
    fn sanitize_strips_control_characters_and_ansi() {
        assert_eq!(sanitize("plain"), "plain");
        assert_eq!(sanitize("a\x1b[31mb\nc\td"), "ab c d");
        assert!(!sanitize("x\x07y").contains('\u{7}'));
    }

    #[test]
    fn collector_error_text_is_sanitized() {
        let app = app_with_snapshot(Snapshot {
            errors: vec!["bad\x1b[31m\nline".to_string()],
            ..Snapshot::default()
        });
        let text = lines_text(&section_lines(&app, 7));
        assert!(text.contains("bad line"), "got: {text:?}");
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn interface_states_render_as_labeled_spans() {
        let app = app_with_snapshot(sample_snapshot());
        let lines = section_lines(&app, 0);
        let header = &lines[0];
        let text = lines_text(std::slice::from_ref(header));
        assert!(text.contains("admin up"), "got: {text:?}");
        assert!(text.contains("oper connected"), "got: {text:?}");

        let admin = header
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "up")
            .expect("admin value span");
        assert_eq!(admin.style.fg, Some(Color::LightGreen));
        let oper = header
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "connected")
            .expect("oper value span");
        assert_eq!(oper.style.fg, Some(Color::LightGreen));
    }

    #[test]
    fn dns_entries_are_separated_by_blank_lines() {
        let app = app_with_snapshot(Snapshot {
            dns: vec![dns_result(true), dns_result(false)],
            ..Snapshot::default()
        });
        let lines = section_lines(&app, 3);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines_text(&lines[1..2]), "");
        assert!(lines_text(&lines[2..3]).contains("FAIL"));
        assert!(lines_text(&lines[3..4]).contains("error: timed out"));
    }

    #[test]
    fn traffic_section_is_unavailable_without_samples() {
        let app = App::new(Config::default());
        let lines = section_lines(&app, 1);
        let text = lines_text(&lines);
        assert!(text.contains(MISSING), "got: {text:?}");
        assert!(text.contains("traffic"), "got: {text:?}");

        let span = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains(MISSING))
            .expect("traffic gap span");
        assert_eq!(span.style.fg, Some(Color::DarkGray));
        assert!(span.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn live_traffic_renders_rates_charts_and_totals() {
        let mut app = App::new(Config::default());
        app.traffic
            .push(2_500_000.0, 640_000.0, 10_485_760, 2_097_152);

        let text = lines_text(&section_lines(&app, 1));
        assert!(text.contains("2.50 MB/s"), "got: {text:?}");
        assert!(text.contains("640.0 KB/s"), "got: {text:?}");
        assert!(text.contains("10.00 MiB"), "got: {text:?}");
        assert!(text.contains("2.00 MiB"), "got: {text:?}");
        assert!(text.contains("Total recv"), "got: {text:?}");
        assert!(text.contains("Total sent"), "got: {text:?}");

        app.selected = 1;
        let screen = screen_text(&render_to_buffer(&app, 80, 24));
        assert!(screen.contains("┌ Down"), "screen: {screen}");
        assert!(screen.contains("┌ Up"), "screen: {screen}");
        assert!(screen.contains('█'), "sparkline bars missing: {screen}");
    }

    #[test]
    fn live_ping_section_renders_targets_and_sparklines() {
        let mut app = App::new(Config::default());
        let target = app.live_pings[0].target.clone();
        app.live_pings[0].push(Some(12.0));
        app.live_pings[0].push(Some(15.0));

        let lines = section_lines(&app, 4);
        let text = lines_text(&lines);
        assert!(text.contains(target.as_str()), "got: {text:?}");
        assert!(text.contains("live"), "got: {text:?}");
        assert!(text.contains("latest 15.0 ms"), "got: {text:?}");
        assert!(text.contains("avg 13.5 ms"), "got: {text:?}");
        assert!(text.contains("loss 0.0%"), "got: {text:?}");
        assert_eq!(
            section_line_count(&app, 4),
            lines.len() + usize::from(SPARK_HEIGHT) * app.live_pings.len()
        );

        app.selected = 4;
        let screen = screen_text(&render_to_buffer(&app, 80, 24));
        assert!(screen.contains(target.as_str()), "screen: {screen}");
        assert!(screen.contains('█'), "sparkline bars missing: {screen}");
    }

    #[test]
    fn live_ping_falls_back_to_snapshot_without_samples() {
        let app = app_with_snapshot(sample_snapshot());
        let text = lines_text(&section_lines(&app, 4));
        assert!(
            text.contains("min/avg/max 10.0/11.0/12.0 ms"),
            "got: {text:?}"
        );
    }

    #[test]
    fn header_section_counter_is_derived_from_section_count() {
        let mut app = App::new(Config::default());
        app.selected = SECTION_COUNT - 1;
        let buffer = render_to_buffer(&app, 80, 24);
        let title = row_text(&buffer, 0);
        assert!(
            title.contains(format!("{SECTION_COUNT}/{SECTION_COUNT} Errors").as_str()),
            "title: {title:?}"
        );
    }

    #[test]
    fn healthy_snapshot_reports_good_status() {
        let mut snapshot = sample_snapshot();
        snapshot.errors.clear();
        assert_eq!(overall_health(Some(&snapshot)), Health::Good);
    }

    #[test]
    fn failed_ping_degrades_status() {
        let snapshot = Snapshot {
            pings: vec![PingResult {
                target: "1.1.1.1".to_string(),
                resolved_ip: Some("1.1.1.1".to_string()),
                sent: 4,
                received: 0,
                loss_percent: 100.0,
                min_ms: None,
                avg_ms: None,
                max_ms: None,
                jitter_ms: None,
                ok: false,
                error: None,
            }],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Bad);
        assert_eq!(overall_health(None), Health::Unknown);
    }

    #[test]
    fn error_only_snapshot_is_a_warning() {
        let snapshot = Snapshot {
            errors: vec!["collector failed".to_string()],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Warn);
    }

    #[test]
    fn wifi_disconnect_is_bad() {
        let snapshot = Snapshot {
            wifi: Some(WifiInfo {
                state: "disconnected".to_string(),
                ..WifiInfo::default()
            }),
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Bad);
    }

    #[test]
    fn interface_down_warns() {
        let snapshot = Snapshot {
            interfaces: vec![interface_with_oper("down")],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Warn);
    }

    #[test]
    fn interfaces_without_probes_are_unknown() {
        let snapshot = Snapshot {
            interfaces: vec![interface_with_oper("up")],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Unknown);
    }

    #[test]
    fn all_dns_failures_are_bad() {
        let snapshot = Snapshot {
            dns: vec![dns_result(false), dns_result(false)],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Bad);
    }

    #[test]
    fn partial_dns_failure_is_a_warning() {
        let snapshot = Snapshot {
            dns: vec![dns_result(true), dns_result(false)],
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Warn);
    }

    #[test]
    fn throughput_failure_is_bad() {
        let snapshot = Snapshot {
            throughput: Some(ThroughputResult {
                url: "https://example.test/file".to_string(),
                bytes: 0,
                elapsed: Duration::from_secs(1),
                mbps: 0.0,
                ok: false,
                error: Some("connection reset".to_string()),
            }),
            ..Snapshot::default()
        };
        assert_eq!(overall_health(Some(&snapshot)), Health::Bad);
    }
}
