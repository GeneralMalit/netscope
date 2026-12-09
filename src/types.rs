use std::collections::VecDeque;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Good,
    Warn,
    Bad,
    Unknown,
}

#[derive(Debug, Clone, Default)]
pub struct InterfaceInfo {
    pub name: String,
    pub mac: String,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
    pub gateway: Option<String>,
    pub dns_servers: Vec<String>,
    pub admin_state: String,
    pub oper_state: String,
    pub speed_mbps: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct WifiInfo {
    pub interface: String,
    pub ssid: Option<String>,
    pub bssid: Option<String>,
    pub state: String,
    pub signal_percent: Option<u8>,
    pub rssi_dbm_approx: Option<i32>,
    pub radio_type: Option<String>,
    pub authentication: Option<String>,
    pub channel: Option<u32>,
    pub receive_mbps: Option<u64>,
    pub transmit_mbps: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DnsResult {
    pub server: String,
    pub name: String,
    pub resolved: Vec<String>,
    pub elapsed: Duration,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PingResult {
    pub target: String,
    pub resolved_ip: Option<String>,
    pub sent: u32,
    pub received: u32,
    pub loss_percent: f64,
    pub min_ms: Option<f64>,
    pub avg_ms: Option<f64>,
    pub max_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TraceHop {
    pub hop: u32,
    pub probes: Vec<Option<f64>>,
    pub address: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ThroughputResult {
    pub url: String,
    pub bytes: u64,
    pub elapsed: Duration,
    pub mbps: f64,
    pub ok: bool,
    pub error: Option<String>,
}

/// A message produced by the live-monitoring tasks and applied to [`crate::tui::app::App`].
#[derive(Debug, Clone)]
pub enum LiveMsg {
    Ping {
        target: String,
        ms: Option<f64>,
    },
    Traffic {
        down_bps: f64,
        up_bps: f64,
        total_recv_bytes: u64,
        total_sent_bytes: u64,
    },
}

pub const LIVE_CAPACITY: usize = 120;

/// One target's rolling latency samples: newest at the back, capped at [`LIVE_CAPACITY`].
#[derive(Debug, Clone)]
pub struct LivePingSeries {
    pub target: String,
    pub samples: VecDeque<Option<f64>>,
}

impl LivePingSeries {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            samples: VecDeque::with_capacity(LIVE_CAPACITY),
        }
    }

    pub fn push(&mut self, ms: Option<f64>) {
        self.samples.push_back(ms);
        if self.samples.len() > LIVE_CAPACITY {
            self.samples.pop_front();
        }
    }

    /// Most recent latency sample, skipping the holes left by timed-out pings.
    pub fn latest(&self) -> Option<f64> {
        self.samples.iter().rev().find_map(|sample| *sample)
    }

    pub fn avg_ms(&self) -> Option<f64> {
        let (sum, count) = self
            .samples
            .iter()
            .flatten()
            .fold((0.0f64, 0usize), |(sum, count), ms| (sum + ms, count + 1));
        if count == 0 {
            None
        } else {
            Some(sum / count as f64)
        }
    }

    pub fn loss_percent(&self) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let lost = self
            .samples
            .iter()
            .filter(|sample| sample.is_none())
            .count();
        lost as f64 / self.samples.len() as f64 * 100.0
    }

    /// Sparkline heights: 0.1 ms per unit, so 12.34 ms -> 123 and a timeout -> 0.
    pub fn spark_data(&self) -> Vec<u64> {
        self.samples
            .iter()
            .map(|sample| sample.map_or(0, |ms| spark_value(ms * 10.0)))
            .collect()
    }
}

/// Rolling download/upload throughput plus lifetime byte counters.
#[derive(Debug, Clone, Default)]
pub struct LiveTraffic {
    pub down_bps: VecDeque<f64>,
    pub up_bps: VecDeque<f64>,
    pub total_recv_bytes: u64,
    pub total_sent_bytes: u64,
}

impl LiveTraffic {
    pub fn push(&mut self, down_bps: f64, up_bps: f64, total_recv: u64, total_sent: u64) {
        push_capped(&mut self.down_bps, down_bps);
        push_capped(&mut self.up_bps, up_bps);
        self.total_recv_bytes = total_recv;
        self.total_sent_bytes = total_sent;
    }

    /// Sparkline heights: 1 KB/s per unit.
    pub fn down_spark(&self) -> Vec<u64> {
        self.down_bps
            .iter()
            .map(|bps| spark_value(bps / 1000.0))
            .collect()
    }

    pub fn up_spark(&self) -> Vec<u64> {
        self.up_bps
            .iter()
            .map(|bps| spark_value(bps / 1000.0))
            .collect()
    }
}

fn push_capped(samples: &mut VecDeque<f64>, value: f64) {
    samples.push_back(value);
    if samples.len() > LIVE_CAPACITY {
        samples.pop_front();
    }
}

fn spark_value(value: f64) -> u64 {
    value.round().clamp(0.0, 9999.0) as u64
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub generated_at: String,
    pub interfaces: Vec<InterfaceInfo>,
    pub wifi: Option<WifiInfo>,
    pub dns: Vec<DnsResult>,
    pub pings: Vec<PingResult>,
    pub traces: Vec<(String, Vec<TraceHop>)>,
    pub throughput: Option<ThroughputResult>,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_series_caps_at_capacity_and_drops_oldest() {
        let mut series = LivePingSeries::new("1.1.1.1");
        for i in 0..130u32 {
            series.push(Some(f64::from(i)));
        }
        assert_eq!(series.samples.len(), LIVE_CAPACITY);
        assert_eq!(series.samples.front().copied(), Some(Some(10.0)));
        assert_eq!(series.samples.back().copied(), Some(Some(129.0)));
    }

    #[test]
    fn ping_series_latest_avg_and_loss() {
        let mut series = LivePingSeries::new("example.com");
        assert_eq!(series.latest(), None);
        assert_eq!(series.avg_ms(), None);
        assert_eq!(series.loss_percent(), 0.0);

        for sample in [Some(10.0), None, Some(20.0), None] {
            series.push(sample);
        }

        assert_eq!(series.latest(), Some(20.0));
        assert_eq!(series.avg_ms(), Some(15.0));
        assert_eq!(series.loss_percent(), 50.0);

        let mut all_lost = LivePingSeries::new("down");
        all_lost.push(None);
        all_lost.push(None);
        assert_eq!(all_lost.latest(), None);
        assert_eq!(all_lost.avg_ms(), None);
        assert_eq!(all_lost.loss_percent(), 100.0);
    }

    #[test]
    fn ping_spark_scales_and_clamps() {
        let mut series = LivePingSeries::new("spark");
        series.push(None);
        series.push(Some(0.0));
        series.push(Some(12.34));
        series.push(Some(9999.0));
        series.push(Some(50_000.0));
        // Negative values clamp to zero rather than wrapping.
        series.push(Some(-3.0));

        assert_eq!(series.spark_data(), vec![0, 0, 123, 9999, 9999, 0]);
    }

    #[test]
    fn traffic_spark_scales_rates_and_caps() {
        let mut traffic = LiveTraffic::default();
        traffic.push(2048.0, 512.0, 1000, 200);
        traffic.push(999_999_999.0, 0.0, 2000, 300);

        assert_eq!(traffic.down_spark(), vec![2, 9999]);
        assert_eq!(traffic.up_spark(), vec![1, 0]);
        assert_eq!(traffic.total_recv_bytes, 2000);
        assert_eq!(traffic.total_sent_bytes, 300);
    }

    #[test]
    fn traffic_history_caps_at_capacity() {
        let mut traffic = LiveTraffic::default();
        for i in 0..130 {
            traffic.push(f64::from(i), 0.0, 0, 0);
        }
        assert_eq!(traffic.down_bps.len(), LIVE_CAPACITY);
        assert_eq!(traffic.down_bps.front().copied(), Some(10.0));
    }
}
