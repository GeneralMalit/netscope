use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::config::Config;
use crate::tui::render::{self, SECTION_COUNT};
use crate::types::{LiveMsg, LivePingSeries, LiveTraffic, Snapshot};

/// Application state for the interactive TUI.
///
/// The public fields are part of the crate contract: `main.rs` and tests may
/// inspect or replace them directly. Keyboard handling is intentionally small
/// and defensive: `selected` and `scroll` are always clamped before use so an
/// out-of-range value set elsewhere can never cause a panic during rendering.
pub struct App {
    pub snapshot: Option<Snapshot>,
    pub config: Config,
    pub live_pings: Vec<LivePingSeries>,
    pub traffic: LiveTraffic,
    pub selected: usize,
    pub scroll: u16,
    pub message: String,
    quit: bool,
    refresh: bool,
    help: bool,
    viewport: u16,
}

impl App {
    pub fn new(config: Config) -> Self {
        let live_pings = config
            .ping_targets
            .iter()
            .cloned()
            .map(LivePingSeries::new)
            .collect();
        Self {
            snapshot: None,
            config,
            live_pings,
            traffic: LiveTraffic::default(),
            selected: 0,
            scroll: 0,
            message: "No data yet - press r to run diagnostics".to_string(),
            quit: false,
            refresh: false,
            help: false,
            viewport: 1,
        }
    }

    pub fn set_snapshot(&mut self, snap: Snapshot) {
        self.message = if snap.errors.is_empty() {
            "Snapshot collected - all collectors finished".to_string()
        } else {
            format!(
                "Snapshot collected - {} collector error(s); see the Errors section",
                snap.errors.len()
            )
        };
        self.snapshot = Some(snap);
        self.clamp_scroll();
    }

    /// Applies one live-monitoring sample. Pings are appended to the series for
    /// their target, creating one if the task reports an unknown target.
    pub fn apply_live(&mut self, msg: LiveMsg) {
        match msg {
            LiveMsg::Ping { target, ms } => {
                if let Some(series) = self.live_pings.iter_mut().find(|s| s.target == target) {
                    series.push(ms);
                } else {
                    let mut series = LivePingSeries::new(target);
                    series.push(ms);
                    self.live_pings.push(series);
                }
            }
            LiveMsg::Traffic {
                down_bps,
                up_bps,
                total_recv_bytes,
                total_sent_bytes,
            } => {
                self.traffic
                    .push(down_bps, up_bps, total_recv_bytes, total_sent_bytes);
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // Crossterm on Windows reports Press and Release events for every key
        // press. Acting on both double-fires each binding: Tab would skip a
        // section and `?` would open and immediately close the help overlay.
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }

        // Ctrl+C must quit from anywhere, including the help overlay.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }

        // The help overlay is modal: only `?`/Esc close it and `q` quits;
        // every other binding is ignored so nothing changes behind the sheet.
        if self.help {
            match key.code {
                KeyCode::Char('?') | KeyCode::Esc => self.help = false,
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'q') => self.quit = true,
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('?') => self.help = true,
            KeyCode::Esc => self.quit = true,
            // Accept upper case too: CapsLock changes the reported character.
            KeyCode::Char(c) if c.eq_ignore_ascii_case(&'q') => self.quit = true,
            KeyCode::Char(c) if c.eq_ignore_ascii_case(&'r') => {
                self.refresh = true;
                self.message = "Refreshing diagnostics...".to_string();
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => self.cycle(-1),
            KeyCode::Tab => self.cycle(1),
            KeyCode::BackTab => self.cycle(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::PageDown => self.scroll_by(10),
            KeyCode::PageUp => self.scroll_by(-10),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = self.max_scroll(),
            _ => {}
        }
    }

    pub fn should_quit(&self) -> bool {
        self.quit
    }

    pub fn needs_refresh(&self) -> bool {
        self.refresh
    }

    pub fn clear_refresh(&mut self) {
        self.refresh = false;
    }

    /// Records the height of the scrollable section area. `main.rs` calls this
    /// every frame before drawing so scroll/End stay within what is visible.
    pub fn set_viewport(&mut self, inner_height: u16) {
        self.viewport = inner_height.max(1);
        self.clamp_scroll();
    }

    pub(crate) fn help_visible(&self) -> bool {
        self.help
    }

    fn cycle(&mut self, delta: i32) {
        let count = SECTION_COUNT as i32;
        let current = self.selected.min(SECTION_COUNT - 1) as i32;
        self.selected = (current + delta).rem_euclid(count) as usize;
        self.scroll = 0;
    }

    fn scroll_by(&mut self, delta: i32) {
        let max = i64::from(self.max_scroll());
        let next = (i64::from(self.scroll) + i64::from(delta)).clamp(0, max);
        self.scroll = next as u16;
    }

    fn clamp_scroll(&mut self) {
        let max = self.max_scroll();
        if self.scroll > max {
            self.scroll = max;
        }
    }

    fn max_scroll(&self) -> u16 {
        let index = self.selected.min(SECTION_COUNT - 1);
        let lines = render::section_line_count(self, index);
        let inner = usize::from(self.viewport.max(1));
        lines.saturating_sub(inner).min(u16::MAX as usize) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_app() -> App {
        App::new(Config::default())
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::empty()));
    }

    fn snapshot_with_errors(count: usize) -> Snapshot {
        Snapshot {
            generated_at: "2026-12-09 12:00:00".to_string(),
            errors: (0..count)
                .map(|i| format!("collector {i} failed"))
                .collect(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn quit_keys_set_quit_flag() {
        let mut app = make_app();
        assert!(!app.should_quit());
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit());

        let mut app = make_app();
        press(&mut app, KeyCode::Esc);
        assert!(app.should_quit());
    }

    #[test]
    fn refresh_flag_is_one_shot() {
        let mut app = make_app();
        assert!(!app.needs_refresh());
        press(&mut app, KeyCode::Char('r'));
        assert!(app.needs_refresh());
        assert!(app.message.contains("Refreshing"));
        app.clear_refresh();
        assert!(!app.needs_refresh());
    }

    #[test]
    fn tab_cycles_sections_and_wraps() {
        let mut app = make_app();
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.selected, 1);
        for _ in 0..SECTION_COUNT {
            press(&mut app, KeyCode::Tab);
        }
        assert_eq!(app.selected, 1);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.selected, SECTION_COUNT - 1);
    }

    #[test]
    fn shift_tab_moves_backwards() {
        let mut app = make_app();
        let mut event = KeyEvent::new(KeyCode::Tab, KeyModifiers::empty());
        event.modifiers = KeyModifiers::SHIFT;
        app.handle_key(event);
        assert_eq!(app.selected, SECTION_COUNT - 1);
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn question_mark_toggles_help() {
        let mut app = make_app();
        assert!(!app.help_visible());
        press(&mut app, KeyCode::Char('?'));
        assert!(app.help_visible());
        press(&mut app, KeyCode::Char('?'));
        assert!(!app.help_visible());
    }

    #[test]
    fn scroll_is_clamped_to_viewport_height() {
        let mut app = make_app();
        app.set_viewport(10);
        app.set_snapshot(snapshot_with_errors(60));
        app.selected = SECTION_COUNT - 1;

        let line_count = render::section_line_count(&app, app.selected);
        assert!(line_count > 10, "fixture must overflow the viewport");

        press(&mut app, KeyCode::End);
        assert_eq!(app.scroll as usize, line_count - 10);

        for _ in 0..100 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.scroll as usize, line_count - 10);

        press(&mut app, KeyCode::Up);
        assert_eq!(app.scroll as usize, line_count - 11);

        press(&mut app, KeyCode::Home);
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn shrinking_viewport_clamps_scroll() {
        let mut app = make_app();
        app.set_snapshot(snapshot_with_errors(60));
        app.selected = SECTION_COUNT - 1;
        let line_count = render::section_line_count(&app, app.selected);
        assert!(line_count > 40, "fixture must overflow a 40-line viewport");

        press(&mut app, KeyCode::End);
        assert_eq!(app.scroll as usize, line_count - 1);

        app.set_viewport(40);
        assert_eq!(app.scroll as usize, line_count - 40);

        // A zero height is treated as one visible line, matching the renderer.
        app.set_viewport(0);
        press(&mut app, KeyCode::End);
        assert_eq!(app.scroll as usize, line_count - 1);
    }

    #[test]
    fn set_snapshot_reports_error_count() {
        let mut app = make_app();
        app.set_snapshot(snapshot_with_errors(2));
        assert!(app.snapshot.is_some());
        assert!(app.message.contains('2'));
        assert!(app.message.contains("Errors"));
    }

    #[test]
    fn cycling_sections_resets_scroll() {
        let mut app = make_app();
        app.set_snapshot(snapshot_with_errors(60));
        app.selected = SECTION_COUNT - 1;
        press(&mut app, KeyCode::End);
        assert!(app.scroll > 0);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.selected, 0);
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn release_events_are_ignored() {
        let mut app = make_app();

        let mut tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::empty());
        tab.kind = KeyEventKind::Release;
        app.handle_key(tab);
        assert_eq!(app.selected, 0, "Release must not advance the section");

        let mut help = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::empty());
        help.kind = KeyEventKind::Release;
        app.handle_key(help);
        assert!(!app.help_visible(), "Release must not toggle help");

        let mut repeat = KeyEvent::new(KeyCode::Tab, KeyModifiers::empty());
        repeat.kind = KeyEventKind::Repeat;
        app.handle_key(repeat);
        assert_eq!(app.selected, 1, "Repeat should still act like Press");
    }

    #[test]
    fn help_modal_ignores_other_keys() {
        let mut app = make_app();
        press(&mut app, KeyCode::Char('?'));
        assert!(app.help_visible());

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::End);

        assert_eq!(app.selected, 0);
        assert!(!app.needs_refresh());
        assert_eq!(app.scroll, 0);
        assert!(app.help_visible());
    }

    #[test]
    fn esc_closes_help_without_quitting() {
        let mut app = make_app();
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.help_visible());
        assert!(!app.should_quit());
    }

    #[test]
    fn q_quits_while_help_is_open() {
        let mut app = make_app();
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit());
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = make_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit());
    }

    #[test]
    fn shift_q_quits() {
        let mut app = make_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT));
        assert!(app.should_quit());
    }

    #[test]
    fn shift_r_refreshes() {
        let mut app = make_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT));
        assert!(app.needs_refresh());
    }

    #[test]
    fn new_seeds_live_ping_series_from_config_targets() {
        let config = Config {
            ping_targets: vec!["1.1.1.1".to_string(), "example.com".to_string()],
            ..Config::default()
        };
        let app = App::new(config);

        let targets: Vec<&str> = app.live_pings.iter().map(|s| s.target.as_str()).collect();
        assert_eq!(targets, vec!["1.1.1.1", "example.com"]);
        assert!(app.live_pings.iter().all(|s| s.samples.is_empty()));
        assert!(app.traffic.down_bps.is_empty());
        assert_eq!(app.traffic.total_recv_bytes, 0);
    }

    #[test]
    fn apply_live_ping_routes_to_matching_series() {
        let mut app = make_app();
        let target = app.config.ping_targets[0].clone();

        app.apply_live(LiveMsg::Ping {
            target: target.clone(),
            ms: Some(12.5),
        });

        let routed = app
            .live_pings
            .iter()
            .find(|s| s.target == target)
            .expect("seeded series must exist");
        assert_eq!(routed.samples.len(), 1);
        assert_eq!(routed.samples.back().copied().flatten(), Some(12.5));
        assert_eq!(app.live_pings[0].target, target);
        assert!(
            app.live_pings[1].samples.is_empty(),
            "unrelated targets must not receive the sample"
        );
    }

    #[test]
    fn apply_live_ping_creates_unknown_target_series() {
        let mut app = make_app();
        let before = app.live_pings.len();

        app.apply_live(LiveMsg::Ping {
            target: "unknown.example".to_string(),
            ms: None,
        });

        assert_eq!(app.live_pings.len(), before + 1);
        let created = app
            .live_pings
            .last()
            .expect("series must have been appended");
        assert_eq!(created.target, "unknown.example");
        assert_eq!(created.samples.len(), 1);
        assert_eq!(created.samples[0], None);
    }

    #[test]
    fn apply_live_traffic_stores_rates_and_totals() {
        let mut app = make_app();

        app.apply_live(LiveMsg::Traffic {
            down_bps: 2048.0,
            up_bps: 512.0,
            total_recv_bytes: 1000,
            total_sent_bytes: 200,
        });
        app.apply_live(LiveMsg::Traffic {
            down_bps: 4096.0,
            up_bps: 0.0,
            total_recv_bytes: 3000,
            total_sent_bytes: 400,
        });

        assert_eq!(app.traffic.down_bps.len(), 2);
        assert_eq!(app.traffic.up_bps.len(), 2);
        assert_eq!(app.traffic.down_bps.back().copied(), Some(4096.0));
        assert_eq!(app.traffic.up_bps.back().copied(), Some(0.0));
        assert_eq!(app.traffic.total_recv_bytes, 3000);
        assert_eq!(app.traffic.total_sent_bytes, 400);
    }
}
