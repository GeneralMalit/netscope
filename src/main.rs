use std::fmt::Write as _;
use std::io;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use clap::Parser;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyEvent};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};

use netscope::collect::live;
use netscope::collect::orchestrator;
use netscope::config::Config;
use netscope::tui::app::App;
use netscope::tui::render::render;
use netscope::types::{
    DnsResult, InterfaceInfo, LiveMsg, PingResult, Snapshot, ThroughputResult, TraceHop, WifiInfo,
};

#[derive(Parser, Debug)]
#[command(
    name = "netscope",
    version,
    about = "On-demand network connectivity diagnostics"
)]
struct Args {
    /// Run one collection pass, print every section, then exit
    #[arg(long)]
    once: bool,

    /// Seconds between automatic refreshes in interactive mode (minimum 1)
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    refresh: Option<u64>,

    /// Ping count per target
    #[arg(long, value_name = "N")]
    count: Option<u32>,

    /// Ping target; may be repeated
    #[arg(long, value_name = "TARGET")]
    target: Vec<String>,

    /// Skip the throughput download check
    #[arg(long)]
    no_throughput: bool,

    /// Disable the continuous live view (pings and traffic rates)
    #[arg(long)]
    no_live: bool,

    /// Seconds between live samples (1-10)
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=10))]
    live_interval: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config = build_config(&args);

    if args.once {
        let snapshot = orchestrator::gather(&config).await;
        let output = format_snapshot(&snapshot);
        let _ = io::stdout().write_all(output.as_bytes());
        return Ok(());
    }

    run_interactive(config).await
}

fn build_config(args: &Args) -> Config {
    let mut config = Config::default();

    if let Some(refresh) = args.refresh {
        config.refresh_secs = refresh;
    }
    if let Some(count) = args.count {
        config.ping_count = count;
    }
    if !args.target.is_empty() {
        config.ping_targets = args.target.clone();
    }
    if args.no_throughput {
        config.throughput_enabled = false;
    }
    if args.no_live {
        config.live_enabled = false;
    }
    if let Some(secs) = args.live_interval {
        config.live_interval_secs = secs;
    }

    config
}

// ---------------------------------------------------------------------------
// Interactive mode
// ---------------------------------------------------------------------------

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

async fn run_interactive(config: Config) -> Result<()> {
    install_panic_hook();
    // Host terminals (e.g. omp) export NO_COLOR=1 / TERM=dumb, which makes
    // the ratatui backend strip every SGR color. Color encodes health in
    // this TUI, so force it on for interactive mode.
    std::env::remove_var("NO_COLOR");
    if std::env::var("TERM").is_ok_and(|term| term.eq_ignore_ascii_case("dumb")) {
        std::env::set_var("TERM", "xterm-256color");
    }
    let _guard = TerminalGuard;

    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    terminal.hide_cursor()?;

    let (snapshot_tx, mut snapshot_rx) = mpsc::channel::<Snapshot>(8);
    let (live_tx, mut live_rx) = mpsc::channel::<LiveMsg>(256);
    let (key_tx, mut key_rx) = mpsc::channel::<KeyEvent>(64);
    let input_stop = Arc::new(AtomicBool::new(false));
    let input_handle = spawn_input_reader(key_tx, Arc::clone(&input_stop));

    let mut app = App::new(config);
    let mut live_open = app.config.live_enabled;
    if live_open {
        let live_every = Duration::from_secs(app.config.live_interval_secs.max(1));
        spawn_live_pings(&app.config, live_every, live_tx.clone());
        spawn_live_traffic(live_every, live_tx.clone());
    }
    // Only the spawned tasks should keep the live channel alive; dropping the
    // original sender here means a closed channel is visible if they exit.
    drop(live_tx);
    let refresh_every = Duration::from_secs(app.config.refresh_secs.clamp(1, 86_400));

    let mut collecting = true;
    let mut collection_started = Instant::now();
    let mut refresh_pending = false;
    let mut next_refresh = Instant::now() + refresh_every;
    app.message = "collecting...".to_string();
    spawn_collection(&app.config, &snapshot_tx);

    let mut ticker = interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut run_error = None;

    loop {
        let _ = terminal.autoresize();
        let inner_height = match terminal.size() {
            Ok(size) => size.height.saturating_sub(6).max(1),
            Err(error) => {
                run_error = Some(error.into());
                break;
            }
        };
        app.set_viewport(inner_height);
        if let Err(error) = terminal.draw(|frame| render(frame, &app)) {
            run_error = Some(error.into());
            break;
        }

        if collecting && collection_started.elapsed() > Duration::from_secs(120) {
            collecting = false;
            next_refresh = Instant::now() + refresh_every;
            app.message = "collection stalled (>120s) - press r to retry".to_string();
        }

        tokio::select! {
            snapshot = snapshot_rx.recv() => {
                match snapshot {
                    Some(snapshot) => {
                        app.set_snapshot(snapshot);
                        collecting = false;
                        next_refresh = Instant::now() + refresh_every;
                    }
                    None => break,
                }
            }
            msg = live_rx.recv(), if live_open => {
                match msg {
                    Some(msg) => app.apply_live(msg),
                    None => live_open = false,
                }
            }
            key = key_rx.recv() => {
                match key {
                    Some(key) => app.handle_key(key),
                    None => {
                        run_error = Some(anyhow!(
                            "terminal input reader stopped unexpectedly"
                        ));
                        break;
                    }
                }
            }
            _ = ticker.tick() => {}
        }

        if app.should_quit() {
            break;
        }

        let mut start_collection = false;

        if app.needs_refresh() {
            app.clear_refresh();
            if collecting {
                refresh_pending = true;
                app.message = "refresh queued for the running collection".to_string();
            } else {
                start_collection = true;
            }
        }
        if refresh_pending && !collecting {
            refresh_pending = false;
            start_collection = true;
        }
        if !start_collection && !collecting && Instant::now() >= next_refresh {
            start_collection = true;
        }

        if start_collection {
            app.message = "collecting...".to_string();
            collecting = true;
            collection_started = Instant::now();
            next_refresh = Instant::now() + refresh_every;
            spawn_collection(&app.config, &snapshot_tx);
        }
    }

    input_stop.store(true, Ordering::Relaxed);
    drop(key_rx);
    let _ = input_handle.join();

    let cursor_result = terminal.show_cursor();

    match run_error {
        Some(error) => Err(error),
        None => {
            cursor_result?;
            Ok(())
        }
    }
}

/// Runs a collection pass on a background task and delivers the snapshot over
/// `tx`, so terminal input and rendering never wait for network work.
fn spawn_collection(config: &Config, tx: &mpsc::Sender<Snapshot>) {
    let config = config.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let snapshot = orchestrator::gather(&config).await;
        let _ = tx.send(snapshot).await;
    });
}

/// Pings every configured target once per live interval and streams the
/// result until the receiver is dropped.
fn spawn_live_pings(config: &Config, every: Duration, tx: mpsc::Sender<LiveMsg>) {
    for target in &config.ping_targets {
        let target = target.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut ticker = interval(every);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let ms = live::ping_once(&target).await;
                let message = LiveMsg::Ping {
                    target: target.clone(),
                    ms,
                };
                if tx.send(message).await.is_err() {
                    break;
                }
            }
        });
    }
}

/// Samples cumulative interface byte counters once per live interval and
/// streams the rate since the previous sample. The first sample has no
/// predecessor, so its rates are reported as zero.
fn spawn_live_traffic(every: Duration, tx: mpsc::Sender<LiveMsg>) {
    tokio::spawn(async move {
        let mut ticker = interval(every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut previous: Option<(u64, u64, Instant)> = None;
        loop {
            ticker.tick().await;
            let Some((recv, sent)) = live::traffic_totals().await else {
                continue;
            };
            let (down_bps, up_bps) = match previous {
                Some((prev_recv, prev_sent, at)) => {
                    let seconds = at.elapsed().as_secs_f64().max(f64::EPSILON);
                    (
                        recv.saturating_sub(prev_recv) as f64 / seconds,
                        sent.saturating_sub(prev_sent) as f64 / seconds,
                    )
                }
                None => (0.0, 0.0),
            };
            previous = Some((recv, sent, Instant::now()));
            let message = LiveMsg::Traffic {
                down_bps,
                up_bps,
                total_recv_bytes: recv,
                total_sent_bytes: sent,
            };
            if tx.send(message).await.is_err() {
                break;
            }
        }
    });
}

fn spawn_input_reader(
    tx: mpsc::Sender<KeyEvent>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(250)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) => {
                        if tx.blocking_send(key).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => continue,
                Err(_) => break,
            }
        }
    })
}

// ---------------------------------------------------------------------------
// `--once` plain-text output
// ---------------------------------------------------------------------------

fn format_snapshot(snapshot: &Snapshot) -> String {
    let mut out = String::new();

    let _ = writeln!(out, "NETSCOPE SNAPSHOT");
    let _ = writeln!(out, "generated_at: {}", show_str(&snapshot.generated_at));
    let _ = writeln!(out);

    let _ = writeln!(out, "INTERFACES");
    if snapshot.interfaces.is_empty() {
        let _ = writeln!(out, "  unavailable");
    } else {
        for (index, interface) in snapshot.interfaces.iter().enumerate() {
            format_interface(&mut out, index + 1, interface);
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "WIFI");
    match &snapshot.wifi {
        Some(wifi) => format_wifi(&mut out, wifi),
        None => {
            let _ = writeln!(out, "  unavailable");
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "DNS");
    if snapshot.dns.is_empty() {
        let _ = writeln!(out, "  unavailable");
    } else {
        for (index, result) in snapshot.dns.iter().enumerate() {
            format_dns(&mut out, index + 1, result);
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "PING");
    if snapshot.pings.is_empty() {
        let _ = writeln!(out, "  unavailable");
    } else {
        for (index, result) in snapshot.pings.iter().enumerate() {
            format_ping(&mut out, index + 1, result);
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "TRACEROUTE");
    if snapshot.traces.is_empty() {
        let _ = writeln!(out, "  unavailable");
    } else {
        for (target, hops) in &snapshot.traces {
            let _ = writeln!(out, "  target: {}", show_str(target));
            if hops.is_empty() {
                let _ = writeln!(out, "    unavailable");
            } else {
                for hop in hops {
                    format_trace_hop(&mut out, hop);
                }
            }
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "THROUGHPUT");
    match &snapshot.throughput {
        Some(result) => format_throughput(&mut out, result),
        None => {
            let _ = writeln!(out, "  unavailable");
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "ERRORS");
    if snapshot.errors.is_empty() {
        let _ = writeln!(out, "  none");
    } else {
        for error in &snapshot.errors {
            let _ = writeln!(out, "  - {}", show_str(error));
        }
    }

    out
}

fn format_interface(out: &mut String, index: usize, interface: &InterfaceInfo) {
    let _ = writeln!(out, "  [{index}] name: {}", show_str(&interface.name));
    let _ = writeln!(out, "      mac: {}", show_str(&interface.mac));
    let _ = writeln!(out, "      ipv4: {}", show_list(&interface.ipv4));
    let _ = writeln!(out, "      ipv6: {}", show_list(&interface.ipv6));
    let _ = writeln!(out, "      gateway: {}", show_opt(&interface.gateway));
    let _ = writeln!(
        out,
        "      dns_servers: {}",
        show_list(&interface.dns_servers)
    );
    let _ = writeln!(
        out,
        "      admin_state: {}",
        show_str(&interface.admin_state)
    );
    let _ = writeln!(out, "      oper_state: {}", show_str(&interface.oper_state));
    let _ = writeln!(out, "      speed_mbps: {}", show_opt(&interface.speed_mbps));
}

fn format_wifi(out: &mut String, wifi: &WifiInfo) {
    let _ = writeln!(out, "  interface: {}", show_str(&wifi.interface));
    let _ = writeln!(out, "  ssid: {}", show_opt(&wifi.ssid));
    let _ = writeln!(out, "  bssid: {}", show_opt(&wifi.bssid));
    let _ = writeln!(out, "  state: {}", show_str(&wifi.state));
    let _ = writeln!(out, "  signal_percent: {}", show_opt(&wifi.signal_percent));
    let _ = writeln!(
        out,
        "  rssi_dbm_approx: {}",
        show_opt(&wifi.rssi_dbm_approx)
    );
    let _ = writeln!(out, "  radio_type: {}", show_opt(&wifi.radio_type));
    let _ = writeln!(out, "  authentication: {}", show_opt(&wifi.authentication));
    let _ = writeln!(out, "  channel: {}", show_opt(&wifi.channel));
    let _ = writeln!(out, "  receive_mbps: {}", show_opt(&wifi.receive_mbps));
    let _ = writeln!(out, "  transmit_mbps: {}", show_opt(&wifi.transmit_mbps));
}

fn format_dns(out: &mut String, index: usize, result: &DnsResult) {
    let _ = writeln!(out, "  [{index}] server: {}", show_str(&result.server));
    let _ = writeln!(out, "      name: {}", show_str(&result.name));
    let _ = writeln!(out, "      resolved: {}", show_list(&result.resolved));
    let _ = writeln!(
        out,
        "      elapsed_ms: {:.1}",
        result.elapsed.as_secs_f64() * 1000.0
    );
    let _ = writeln!(out, "      ok: {}", result.ok);
    let _ = writeln!(out, "      error: {}", show_error(&result.error));
}

fn format_ping(out: &mut String, index: usize, result: &PingResult) {
    let _ = writeln!(out, "  [{index}] target: {}", show_str(&result.target));
    let _ = writeln!(out, "      resolved_ip: {}", show_opt(&result.resolved_ip));
    let _ = writeln!(out, "      sent: {}", result.sent);
    let _ = writeln!(out, "      received: {}", result.received);
    let _ = writeln!(out, "      loss_percent: {:.1}", result.loss_percent);
    let _ = writeln!(out, "      min_ms: {}", show_opt_f64(result.min_ms));
    let _ = writeln!(out, "      avg_ms: {}", show_opt_f64(result.avg_ms));
    let _ = writeln!(out, "      max_ms: {}", show_opt_f64(result.max_ms));
    let _ = writeln!(out, "      jitter_ms: {}", show_opt_f64(result.jitter_ms));
    let _ = writeln!(out, "      ok: {}", result.ok);
    let _ = writeln!(out, "      error: {}", show_error(&result.error));
}

fn format_trace_hop(out: &mut String, hop: &TraceHop) {
    let probes = if hop.probes.is_empty() {
        "unavailable".to_string()
    } else {
        hop.probes
            .iter()
            .map(|probe| match probe {
                Some(value) => format!("{value:.1}"),
                None => "*".to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let address = hop
        .address
        .as_deref()
        .filter(|address| !address.is_empty())
        .unwrap_or("*");
    let _ = writeln!(
        out,
        "    hop {}: {}  probes_ms: {}",
        hop.hop, address, probes
    );
}

fn format_throughput(out: &mut String, result: &ThroughputResult) {
    let _ = writeln!(out, "  url: {}", show_str(&result.url));
    let _ = writeln!(out, "  bytes: {}", result.bytes);
    let _ = writeln!(
        out,
        "  elapsed_ms: {:.1}",
        result.elapsed.as_secs_f64() * 1000.0
    );
    let _ = writeln!(out, "  mbps: {:.2}", result.mbps);
    let _ = writeln!(out, "  ok: {}", result.ok);
    let _ = writeln!(out, "  error: {}", show_error(&result.error));
}

fn show_str(value: &str) -> &str {
    if value.is_empty() {
        "unavailable"
    } else {
        value
    }
}

fn show_opt<T: std::fmt::Display>(value: &Option<T>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "unavailable".to_string(),
    }
}

fn show_opt_f64(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}"),
        None => "unavailable".to_string(),
    }
}

fn show_list(values: &[String]) -> String {
    if values.is_empty() {
        "unavailable".to_string()
    } else {
        values.join(", ")
    }
}

fn show_error(value: &Option<String>) -> String {
    match value.as_deref() {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => "none".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample_snapshot() -> Snapshot {
        Snapshot {
            generated_at: "2026-01-02 03:04:05".to_string(),
            interfaces: vec![InterfaceInfo {
                name: "Ethernet".to_string(),
                mac: "aa:bb:cc:dd:ee:ff".to_string(),
                ipv4: vec!["192.168.1.20".to_string()],
                ipv6: vec!["fe80::1".to_string()],
                gateway: Some("192.168.1.1".to_string()),
                dns_servers: vec!["1.1.1.1".to_string()],
                admin_state: "up".to_string(),
                oper_state: "up".to_string(),
                speed_mbps: Some(1000),
            }],
            wifi: Some(WifiInfo {
                interface: "Wi-Fi".to_string(),
                ssid: Some("homelab".to_string()),
                bssid: Some("11:22:33:44:55:66".to_string()),
                state: "connected".to_string(),
                signal_percent: Some(82),
                rssi_dbm_approx: Some(-58),
                radio_type: Some("802.11ac".to_string()),
                authentication: Some("WPA2-Personal".to_string()),
                channel: Some(44),
                receive_mbps: Some(866),
                transmit_mbps: Some(780),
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
                jitter_ms: Some(1.0),
                ok: true,
                error: None,
            }],
            traces: vec![(
                "1.1.1.1".to_string(),
                vec![TraceHop {
                    hop: 1,
                    probes: vec![Some(1.5), None, Some(2.5)],
                    address: Some("192.168.1.1".to_string()),
                }],
            )],
            throughput: Some(ThroughputResult {
                url: "https://speed.cloudflare.com/__down?bytes=1024".to_string(),
                bytes: 1024,
                elapsed: Duration::from_millis(500),
                mbps: 16.384,
                ok: true,
                error: None,
            }),
            errors: vec!["wifi: netsh failed".to_string()],
        }
    }

    #[test]
    fn formats_every_section_and_field() {
        let out = format_snapshot(&sample_snapshot());

        for heading in [
            "INTERFACES",
            "WIFI",
            "DNS",
            "PING",
            "TRACEROUTE",
            "THROUGHPUT",
            "ERRORS",
        ] {
            assert!(out.contains(heading), "missing heading {heading}");
        }

        assert!(out.contains("generated_at: 2026-01-02 03:04:05"));
        assert!(out.contains("mac: aa:bb:cc:dd:ee:ff"));
        assert!(out.contains("ipv4: 192.168.1.20"));
        assert!(out.contains("ipv6: fe80::1"));
        assert!(out.contains("gateway: 192.168.1.1"));
        assert!(out.contains("speed_mbps: 1000"));
        assert!(out.contains("ssid: homelab"));
        assert!(out.contains("signal_percent: 82"));
        assert!(out.contains("rssi_dbm_approx: -58"));
        assert!(out.contains("channel: 44"));
        assert!(out.contains("receive_mbps: 866"));
        assert!(out.contains("resolved: 104.16.132.229"));
        assert!(out.contains("elapsed_ms: 12.0"));
        assert!(out.contains("sent: 4"));
        assert!(out.contains("received: 4"));
        assert!(out.contains("loss_percent: 0.0"));
        assert!(out.contains("avg_ms: 11.00"));
        assert!(out.contains("hop 1: 192.168.1.1  probes_ms: 1.5, *, 2.5"));
        assert!(out.contains("bytes: 1024"));
        assert!(out.contains("mbps: 16.38"));
        assert!(out.contains("  - wifi: netsh failed"));
    }

    #[test]
    fn formats_empty_snapshot_without_panicking() {
        let out = format_snapshot(&Snapshot::default());

        for heading in [
            "INTERFACES",
            "WIFI",
            "DNS",
            "PING",
            "TRACEROUTE",
            "THROUGHPUT",
            "ERRORS",
        ] {
            assert!(out.contains(heading), "missing heading {heading}");
        }
        assert!(out.contains("unavailable"));
        assert!(out.ends_with("  none\n"));
    }

    #[test]
    fn formats_failed_checks_with_loss_and_missing_probes() {
        let snapshot = Snapshot {
            generated_at: String::new(),
            interfaces: Vec::new(),
            wifi: None,
            dns: vec![DnsResult {
                server: "8.8.8.8".to_string(),
                name: "google.com".to_string(),
                resolved: Vec::new(),
                elapsed: Duration::from_millis(1000),
                ok: false,
                error: Some("timeout".to_string()),
            }],
            pings: vec![PingResult {
                target: "1.1.1.1".to_string(),
                resolved_ip: None,
                sent: 4,
                received: 0,
                loss_percent: 100.0,
                min_ms: None,
                avg_ms: None,
                max_ms: None,
                jitter_ms: None,
                ok: false,
                error: Some("request timed out".to_string()),
            }],
            traces: vec![(
                "1.1.1.1".to_string(),
                vec![TraceHop {
                    hop: 2,
                    probes: vec![None, None],
                    address: None,
                }],
            )],
            throughput: Some(ThroughputResult {
                url: "https://speed.cloudflare.com/__down?bytes=1024".to_string(),
                bytes: 0,
                elapsed: Duration::from_millis(2000),
                mbps: 0.0,
                ok: false,
                error: Some("connection reset".to_string()),
            }),
            errors: vec!["ping 1.1.1.1: request timed out".to_string()],
        };

        let out = format_snapshot(&snapshot);

        assert!(out.contains("generated_at: unavailable"));
        assert!(out.contains("resolved: unavailable"));
        assert!(out.contains("elapsed_ms: 1000.0"));
        assert!(out.contains("loss_percent: 100.0"));
        assert!(out.contains("min_ms: unavailable"));
        assert!(out.contains("hop 2: *  probes_ms: *, *"));
        assert!(out.contains("mbps: 0.00"));
        assert!(out.contains("error: timeout"));
        assert!(out.contains("error: connection reset"));
        assert!(out.contains("  - ping 1.1.1.1: request timed out"));
    }

    #[test]
    fn cli_overrides_apply_to_default_config() {
        let args = Args::parse_from([
            "netscope",
            "--refresh",
            "7",
            "--count",
            "2",
            "--target",
            "a.example",
            "--target",
            "b.example",
            "--no-throughput",
        ]);

        let config = build_config(&args);

        assert_eq!(config.refresh_secs, 7);
        assert_eq!(config.ping_count, 2);
        assert_eq!(config.ping_targets.join(","), "a.example,b.example");
        assert!(!config.throughput_enabled);
        assert_eq!(config.trace_target, "1.1.1.1");
        assert!(config.live_enabled);
        assert_eq!(config.live_interval_secs, 1);
    }

    #[test]
    fn live_flags_override_default_config() {
        let args = Args::parse_from(["netscope", "--no-live", "--live-interval", "5"]);

        let config = build_config(&args);

        assert!(!config.live_enabled);
        assert_eq!(config.live_interval_secs, 5);
    }

    #[test]
    fn live_interval_rejects_out_of_range_values() {
        assert!(Args::try_parse_from(["netscope", "--live-interval", "0"]).is_err());
        assert!(Args::try_parse_from(["netscope", "--live-interval", "11"]).is_err());
    }
}
