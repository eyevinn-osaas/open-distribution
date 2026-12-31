//! Periodic measurements in the log, for tuning on a node that cannot be reached otherwise. Every
//! `STATS_INTERVAL_SECONDS` (default 30, 0 is off). Only numbers and thread names are logged.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::App;
use crate::monitor;

/// Threads listed per sample, busiest first.
const THREADS: usize = 16;
/// Linux reports thread CPU time in ticks of 10 ms on every architecture we build for.
const TICKS_PER_SECOND: f64 = 100.0;

/// CPU time in ticks and name of one `/proc/.../stat` line. The name is in parentheses and may
/// itself contain spaces and parentheses.
fn parse_stat(line: &str) -> Option<(&str, u64)> {
    let (head, tail) = line.rsplit_once(") ")?;
    let name = head.split_once('(')?.1;
    let mut fields = tail.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some((name, user + system))
}

fn numbered(path: &str) -> impl Iterator<Item = u32> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
}

/// Every thread in the container: (process, thread) to (label, ticks).
fn threads() -> HashMap<(u32, u32), (String, u64)> {
    let mut all = HashMap::new();
    let own = std::process::id();
    for pid in numbered("/proc") {
        // The service is not dumpable, but it can always read itself through `self`.
        let dir = if pid == own {
            "/proc/self".to_string()
        } else {
            format!("/proc/{pid}")
        };
        let Ok(process) = std::fs::read_to_string(format!("{dir}/comm")) else {
            continue;
        };
        for tid in numbered(&format!("{dir}/task")) {
            let Ok(line) = std::fs::read_to_string(format!("{dir}/task/{tid}/stat")) else {
                continue;
            };
            if let Some((name, ticks)) = parse_stat(&line) {
                all.insert((pid, tid), (format!("{}/{name}", process.trim()), ticks));
            }
        }
    }
    all
}

/// Cores used per thread label since the previous sample. Threads with the same label are summed.
fn busiest(
    before: &HashMap<(u32, u32), (String, u64)>,
    after: &HashMap<(u32, u32), (String, u64)>,
    seconds: f64,
) -> Vec<(String, f64)> {
    let mut by_label: HashMap<&str, u64> = HashMap::new();
    for (id, (label, ticks)) in after {
        let earlier = before.get(id).map_or(0, |(_, t)| *t);
        *by_label.entry(label).or_default() += ticks.saturating_sub(earlier);
    }
    let mut list: Vec<(String, f64)> = by_label
        .into_iter()
        .map(|(label, ticks)| {
            let cores = ticks as f64 / TICKS_PER_SECOND / seconds;
            (label.to_string(), (cores * 1000.0).round() / 1000.0)
        })
        .filter(|(_, cores)| *cores > 0.0)
        .collect();
    list.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list.truncate(THREADS);
    list
}

/// The columns of `nvidia-smi dmon`, named by its header line.
fn parse_dmon(text: &str) -> Option<Value> {
    let mut lines = text.lines();
    let header = lines.next()?.strip_prefix('#')?;
    let values = lines.find(|l| !l.trim_start().starts_with('#'))?;
    let map: serde_json::Map<String, Value> = header
        .split_whitespace()
        .zip(values.split_whitespace())
        .map(|(k, v)| {
            (
                k.to_string(),
                v.parse::<f64>().map_or(Value::Null, |n| json!(n)),
            )
        })
        .collect();
    Some(Value::Object(map))
}

/// PCIe traffic of the whole card in MB/s (`rxpci`, `txpci`) and its engine use.
async fn dmon() -> Option<Value> {
    let output = monitor::nvidia_smi(&["dmon", "-s", "ut", "-c", "1"]).await?;
    parse_dmon(&output)
}

#[derive(Clone, Copy)]
struct Counts {
    at: Instant,
    input: u64,
    program: u64,
    muxed: u64,
    graphics: u64,
}

fn counts(app: &App) -> Counts {
    Counts {
        at: Instant::now(),
        input: app.input.video_frames.load(Ordering::Relaxed),
        program: app.program.frames.load(Ordering::Relaxed),
        muxed: app.program.muxed_buffers.load(Ordering::Relaxed),
        graphics: app.graphics_stats.frames.load(Ordering::Relaxed),
    }
}

pub async fn run(app: Arc<App>, interval: Duration) {
    let gpu = app.backend == "nvidia";
    let mut sampler = monitor::Sampler::default();
    sampler.sample(false).await;
    let mut last = (counts(&app), threads());
    loop {
        tokio::time::sleep(interval).await;
        let resources = sampler.sample(gpu).await;
        let pci = if gpu { dmon().await } else { None };
        let now = (counts(&app), threads());
        let seconds = (now.0.at - last.0.at).as_secs_f64();
        let rate = |a: u64, b: u64| (b.saturating_sub(a) as f64 / seconds * 10.0).round() / 10.0;
        let stats = json!({
            "resources": resources,
            "dmon": pci,
            "inputFps": rate(last.0.input, now.0.input),
            "programFps": rate(last.0.program, now.0.program),
            "muxedPerSecond": rate(last.0.muxed, now.0.muxed),
            "graphicsFps": rate(last.0.graphics, now.0.graphics),
            "composeLatencyMaxMs": app.program.take_compose_latency_ms(),
            "threads": busiest(&last.1, &now.1, seconds),
        });
        tracing::info!(%stats, "stats");
        last = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_thread_time_past_an_awkward_name() {
        let line = "7 (queue) 1:src) S 1 7 7 0 -1 4194304 1 0 0 0 250 50 0 0 20 0 1 0 100 0 0";
        assert_eq!(parse_stat(line), Some(("queue) 1:src", 300)));
    }

    #[test]
    fn sums_threads_with_the_same_name() {
        let sample = |a: u64, b: u64| {
            HashMap::from([
                ((1, 1), ("p/worker".to_string(), a)),
                ((1, 2), ("p/worker".to_string(), b)),
            ])
        };
        assert_eq!(
            busiest(&sample(100, 100), &sample(150, 200), 1.0),
            vec![("p/worker".to_string(), 1.5)]
        );
    }

    #[test]
    fn names_dmon_columns_from_the_header() {
        let text = "# gpu    sm   mem   enc   dec  rxpci  txpci\n# Idx     %     %     %     %   MB/s   MB/s\n    0    12     4    30     9    410      -\n";
        let row = parse_dmon(text).unwrap();
        assert_eq!(row["rxpci"], 410.0);
        assert_eq!(row["enc"], 30.0);
        assert_eq!(row["txpci"], Value::Null);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_its_own_threads() {
        let before = threads();
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(200) {}
        let busy = busiest(&before, &threads(), started.elapsed().as_secs_f64());
        assert!(busy.iter().any(|(_, cores)| *cores > 0.3), "{busy:?}");
    }
}
