//! HTTPS throughput probe.
//!
//! Streams a response body and measures wall time from just before the request
//! is sent through the last received chunk, so the reported figure reflects the
//! whole transfer rather than only the gap between the first and last chunk.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use futures_util::StreamExt;

use crate::types::ThroughputResult;

/// Total request timeout, covering connect plus the whole body read.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Floor for the measurement window. Sub-millisecond windows are timer noise:
/// dividing measured bytes by them inflates the rate by orders of magnitude, so
/// a fast transfer is reported over at least this much wall time.
const MIN_ELAPSED: Duration = Duration::from_millis(1);

/// Downloads `url` and reports how fast the body arrived.
///
/// Returns `Err` when the request fails (connect error, non-2xx status, broken
/// body stream) or when the response body contains no bytes at all; only a
/// real transfer produces a result with `ok` set.
pub async fn collect(url: &str) -> anyhow::Result<ThroughputResult> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("netscope/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client for throughput test")?;

    // Start the clock before `send` so the window covers the whole transfer,
    // not just the streamed body.
    let started = Instant::now();
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("requesting throughput URL {url}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("throughput URL {url} returned HTTP {status}"));
    }

    let mut stream = response.bytes_stream();
    let mut bytes: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .with_context(|| format!("reading throughput body from {url} after {bytes} bytes"))?;
        bytes = bytes.saturating_add(chunk.len() as u64);
    }

    finish(url, bytes, started.elapsed())
}

/// Turn the raw counters into a result.
///
/// An empty body is a failed probe, not a zero-rate success. The window is
/// floored at [`MIN_ELAPSED`] so a sub-millisecond transfer still reports its
/// measured bytes without inflating the derived rate; `elapsed` is the wall
/// time from request start to the last chunk.
fn finish(url: &str, bytes: u64, elapsed: Duration) -> anyhow::Result<ThroughputResult> {
    if bytes == 0 {
        bail!("throughput URL {url}: response body was empty");
    }

    let elapsed = elapsed.max(MIN_ELAPSED);

    Ok(ThroughputResult {
        url: url.to_string(),
        bytes,
        elapsed,
        mbps: megabits_per_second(bytes, elapsed),
        error: None,
        ok: true,
    })
}

/// `bytes * 8 / seconds / 1_000_000` over the floored window.
fn megabits_per_second(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.max(MIN_ELAPSED).as_secs_f64();
    bytes as f64 * 8.0 / secs / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mbps_matches_contract_formula() {
        // 1 MB received in exactly one second is 8 Mbps.
        let mbps = megabits_per_second(1_000_000, Duration::from_secs(1));
        assert!((mbps - 8.0).abs() < 1e-9, "unexpected mbps: {mbps}");
    }

    #[test]
    fn mbps_uses_fractional_seconds() {
        // 500 KiB over 0.25 s => 500 * 1024 * 8 / 0.25 / 1e6 = 16.384 Mbps.
        let mbps = megabits_per_second(500 * 1024, Duration::from_micros(250_000));
        assert!((mbps - 16.384).abs() < 1e-6, "unexpected mbps: {mbps}");
    }

    #[test]
    fn rate_is_floored_to_the_one_millisecond_window() {
        // A zero-length window is impossible after the clamp; the helper must
        // use the same floor instead of dividing by zero.
        let mbps = megabits_per_second(1024, Duration::ZERO);
        assert!((mbps - 8.192).abs() < 1e-9, "unexpected mbps: {mbps}");
        assert_eq!(MIN_ELAPSED, Duration::from_millis(1));
    }

    #[test]
    fn zero_byte_transfer_is_an_error() {
        let url = "https://example.test/empty";
        let error = finish(url, 0, Duration::from_millis(5))
            .expect_err("an empty body must not be reported as a successful transfer");
        let message = format!("{error:#}");
        assert!(message.contains("empty"), "unexpected error: {message}");
        assert!(message.contains(url), "error must name the URL: {message}");
    }

    #[test]
    fn fast_transfer_keeps_bytes_over_the_floored_window() {
        // 2 KiB finishing in 40 µs would otherwise read as ~409 Gbps; the
        // measured bytes are kept and the window is reported as 1 ms.
        let result = finish(
            "https://example.test/fast",
            2 * 1024,
            Duration::from_micros(40),
        )
        .expect("a completed transfer must succeed");

        assert_eq!(result.bytes, 2 * 1024);
        assert_eq!(result.elapsed, MIN_ELAPSED);
        assert!(result.ok);
        assert!(
            (result.mbps - 16.384).abs() < 1e-6,
            "unexpected mbps: {}",
            result.mbps
        );
    }
}
