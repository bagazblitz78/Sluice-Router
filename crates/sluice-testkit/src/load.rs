//! Closed-loop load generator with host-safety limits, and its report types.

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Stage {
    pub scenario: String,
    pub concurrency: usize,
    pub seconds: f64,
    pub requests: u64,
    pub errors: u64,
    pub rps: f64,
    pub tokens_per_second: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub ttft_p50_ms: f64,
    pub ttft_p99_ms: f64,
    pub host_cpu_percent: f64,
    pub gateway_cpu_percent: Option<f64>,
    pub gateway_rss_mb: Option<f64>,
    pub stopped_because: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Host {
    /// (busy, total) jiffies.
    cpu: (u64, u64),
    pub mem_used_percent: f64,
    pub swap_used_kb: u64,
}

impl Host {
    pub fn read() -> Self {
        let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
        let f: Vec<u64> = stat.lines().next().unwrap_or_default().split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
        let total: u64 = f.iter().take(8).sum();
        let idle = f.get(3).copied().unwrap_or(0) + f.get(4).copied().unwrap_or(0);
        let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let get = |k: &str| {
            mem.lines()
                .find(|l| l.starts_with(k))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let t = get("MemTotal:").max(1);
        Self {
            cpu: (total.saturating_sub(idle), total),
            mem_used_percent: 100.0 * (t - get("MemAvailable:").min(t)) as f64 / t as f64,
            swap_used_kb: get("SwapTotal:").saturating_sub(get("SwapFree:")),
        }
    }
    pub fn cpu_since(&self, earlier: &Host) -> f64 {
        let d = self.cpu.1.saturating_sub(earlier.cpu.1);
        if d == 0 { 0.0 } else { 100.0 * self.cpu.0.saturating_sub(earlier.cpu.0) as f64 / d as f64 }
    }
}

/// (rss MiB, cumulative CPU seconds) of a process.
pub fn process(pid: u32) -> Option<(f64, f64)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = s.rsplit(')').next()?.split_whitespace().collect();
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    // Linux reports in USER_HZ, which is 100 on every supported architecture.
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss: f64 = status.lines().find(|l| l.starts_with("VmRSS:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some((rss / 1024.0, (n(11)? + n(12)?) as f64 / 100.0))
}

fn pct(v: &[u32], q: f64) -> f64 {
    if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0 }
}

#[derive(Clone)]
pub struct Target {
    pub url: String,
    pub key: String,
    pub body: serde_json::Value,
    pub pid: Option<u32>,
}

/// Drives `concurrency` workers for `time`, stopping early if the host is under
/// pressure. A response counts as an error unless it is 2xx and complete.
pub async fn stage(name: &str, t: &Target, concurrency: usize, time: Duration) -> Stage {
    let http = reqwest::Client::builder().no_proxy().pool_max_idle_per_host(concurrency).build().unwrap_or_default();
    let stream = t.body["stream"] == true;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (errors, tokens) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    // (latency, ttft) in microseconds
    let samples: Arc<Mutex<Vec<(u32, u32)>>> = Default::default();
    let (h0, p0, started) = (Host::read(), t.pid.and_then(process), Instant::now());
    let mut workers = vec![];
    for w in 0..concurrency {
        let (http, t, stop, errors, tokens, samples) =
            (http.clone(), t.clone(), stop.clone(), errors.clone(), tokens.clone(), samples.clone());
        workers.push(tokio::spawn(async move {
            // Spread connection setup over the first moments.
            tokio::time::sleep(Duration::from_micros(w as u64 * 300)).await;
            let mut mine = vec![];
            while !stop.load(Ordering::Relaxed) {
                let at = Instant::now();
                let mut first = None;
                let mut tail = Vec::new();
                let ok = async {
                    let mut r = http.post(&t.url).bearer_auth(&t.key).json(&t.body).send().await.ok()?;
                    if !r.status().is_success() {
                        return None;
                    }
                    let mut n = 0;
                    while let Some(c) = r.chunk().await.ok()? {
                        first.get_or_insert_with(|| at.elapsed());
                        n += c.windows(9).filter(|w| w == b"\"content\"").count() as u64;
                        tail.extend_from_slice(&c);
                        let cut = tail.len().saturating_sub(64);
                        tail.drain(..cut);
                    }
                    (!stream || tail.windows(6).any(|w| w == b"[DONE]")).then_some(n)
                };
                match tokio::time::timeout(Duration::from_secs(60), ok).await {
                    Ok(Some(n)) => {
                        tokens.fetch_add(if stream { n.saturating_sub(1) } else { 5 }, Ordering::Relaxed);
                        let us = |d: Duration| d.as_micros().min(u32::MAX as u128) as u32;
                        mine.push((us(at.elapsed()), us(first.unwrap_or_default())));
                    }
                    _ => {
                        errors.fetch_add(1, Ordering::Relaxed);
                        // Do not turn refusals into a busy loop.
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
            samples.lock().await.extend(mine);
        }));
    }
    let mut why = None;
    let mut last = h0;
    let mut hot = 0;
    while started.elapsed() < time {
        tokio::time::sleep(Duration::from_millis(500).min(time.saturating_sub(started.elapsed()))).await;
        let h = Host::read();
        hot = if h.cpu_since(&last) > 75.0 { hot + 1 } else { 0 };
        last = h;
        if hot >= 3 {
            why = Some("host CPU above 75%".to_string());
        } else if h.mem_used_percent > 75.0 && h.mem_used_percent > h0.mem_used_percent + 1.0 {
            why = Some(format!("host memory at {:.0}%", h.mem_used_percent));
        } else if h.swap_used_kb > h0.swap_used_kb + 65_536 {
            why = Some("swap is growing".into());
        }
        if why.is_some() {
            break;
        }
    }
    let (h1, p1, secs) = (Host::read(), t.pid.and_then(process), started.elapsed().as_secs_f64());
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        let _ = w.await;
    }
    let s = samples.lock().await;
    let (mut lat, mut ttft): (Vec<u32>, Vec<u32>) = s.iter().copied().unzip();
    lat.sort_unstable();
    ttft.sort_unstable();
    let secs_total = started.elapsed().as_secs_f64();
    Stage {
        scenario: name.into(),
        concurrency,
        seconds: secs_total,
        requests: lat.len() as u64,
        errors: errors.load(Ordering::Relaxed),
        rps: lat.len() as f64 / secs_total,
        tokens_per_second: tokens.load(Ordering::Relaxed) as f64 / secs_total,
        p50_ms: pct(&lat, 0.5),
        p95_ms: pct(&lat, 0.95),
        p99_ms: pct(&lat, 0.99),
        ttft_p50_ms: pct(&ttft, 0.5),
        ttft_p99_ms: pct(&ttft, 0.99),
        host_cpu_percent: h1.cpu_since(&h0),
        gateway_cpu_percent: p0.zip(p1).map(|(a, b)| 100.0 * (b.1 - a.1) / secs),
        gateway_rss_mb: p1.map(|p| p.0),
        stopped_because: why,
    }
}
