#[derive(Debug, Clone)]
pub struct Config {
    pub ping_targets: Vec<String>,
    pub dns_names: Vec<String>,
    pub dns_servers: Vec<String>,
    pub trace_target: String,
    pub throughput_url: String,
    pub ping_count: u32,
    pub max_hops: u32,
    pub refresh_secs: u64,
    pub throughput_enabled: bool,
    pub live_enabled: bool,
    pub live_interval_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ping_targets: vec![
                "1.1.1.1".to_string(),
                "8.8.8.8".to_string(),
                "cloudflare.com".to_string(),
            ],
            dns_names: vec!["cloudflare.com".to_string(), "google.com".to_string()],
            dns_servers: vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()],
            trace_target: "1.1.1.1".to_string(),
            throughput_url: "https://speed.cloudflare.com/__down?bytes=5242880".to_string(),
            ping_count: 4,
            max_hops: 30,
            refresh_secs: 30,
            throughput_enabled: true,
            live_enabled: true,
            live_interval_secs: 1,
        }
    }
}
