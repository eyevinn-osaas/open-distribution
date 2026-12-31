//! What the monitor page shows besides the stills: recent warnings and errors, CPU, memory and GPU
//! use, and the addresses to connect to.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, Layer};

use crate::gst_util;

const LOG_ENTRIES: usize = 100;
/// Samples younger than this are reused, so several viewers do not add load.
const SAMPLE_AGE: Duration = Duration::from_millis(1500);

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    at_ms: u64,
    level: &'static str,
    message: String,
    count: u64,
}

static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

/// Keeps the latest warnings and errors in memory.
pub struct LogBuffer;

#[derive(Default)]
struct Message {
    text: String,
    fields: String,
}

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.text, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for LogBuffer {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => "error",
            tracing::Level::WARN => "warning",
            _ => return,
        };
        let mut message = Message::default();
        event.record(&mut message);
        remember(level, gst_util::redact(&(message.text + &message.fields)));
    }
}

fn remember(level: &'static str, message: String) {
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut log = LOG.lock().unwrap();
    // A repeated message moves to the end instead of pushing the others out.
    let count = match log
        .iter()
        .position(|e| e.level == level && e.message == message)
    {
        Some(i) => log.remove(i).map_or(1, |e| e.count + 1),
        None => 1,
    };
    log.push_back(Entry {
        at_ms,
        level,
        message,
        count,
    });
    if log.len() > LOG_ENTRIES {
        log.pop_front();
    }
}

/// Newest first.
pub fn log() -> Value {
    json!(LOG
        .lock()
        .unwrap()
        .iter()
        .rev()
        .cloned()
        .collect::<Vec<_>>())
}

/// The other end of an SRT Splice stream: what publishes is received with `request`, and the other
/// way round. `None` if the URL is not such a stream.
pub fn splice_peer(url: &str) -> Option<String> {
    for equals in ["=", "%3D", "%3d"] {
        for (from, to) in [("publish", "request"), ("request", "publish")] {
            let mode = format!("m{equals}{from}");
            if url.starts_with("srt://") && url.contains("streamid=") && url.contains(&mode) {
                return Some(url.replace(&mode, &format!("m{equals}{to}")));
            }
        }
    }
    None
}

#[derive(Default)]
pub struct Sampler {
    cpu: Option<(u64, Instant)>,
    taken: Option<Instant>,
    value: Value,
}

fn read_number(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Microseconds of CPU time used by everything in the container, the renderer included.
fn cpu_usage() -> Option<u64> {
    std::fs::read_to_string("/sys/fs/cgroup/cpu.stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .parse()
        .ok()
}

/// Cores the container may use: its quota, or else every core of the host.
fn cpu_limit() -> Option<f64> {
    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .ok()
        .and_then(|s| {
            let (quota, period) = s.trim().split_once(' ')?;
            Some(quota.parse::<f64>().ok()? / period.parse::<f64>().ok()?)
        });
    quota.or_else(|| Some(std::thread::available_parallelism().ok()?.get() as f64))
}

const GPU_FIELDS: [(&str, &str); 7] = [
    ("name", "name"),
    ("utilization.gpu", "gpuPercent"),
    ("memory.used", "memoryUsedMib"),
    ("memory.total", "memoryTotalMib"),
    ("temperature.gpu", "temperatureC"),
    // Unknown to older drivers, which then reject the whole query.
    ("utilization.encoder", "encoderPercent"),
    ("utilization.decoder", "decoderPercent"),
];

fn parse_gpu(line: &str, fields: &[(&str, &str)]) -> Value {
    let mut gpu = serde_json::Map::new();
    for ((_, key), value) in fields.iter().zip(line.split(',').map(str::trim)) {
        let value = match value.parse::<f64>() {
            Ok(n) => json!(n),
            Err(_) if *key == "name" => json!(value),
            Err(_) => Value::Null,
        };
        gpu.insert((*key).into(), value);
    }
    Value::Object(gpu)
}

/// Standard output of `nvidia-smi`, or nothing if it fails or hangs.
pub async fn nvidia_smi(args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new("nvidia-smi");
    command
        .args(args)
        .kill_on_drop(true)
        // The environment holds the secrets, and the renderer could read a child's.
        .env_clear();
    for name in ["PATH", "LD_LIBRARY_PATH"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(3), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

async fn query_gpu(fields: &[(&str, &str)]) -> Option<Value> {
    let query: Vec<&str> = fields.iter().map(|(q, _)| *q).collect();
    let text = nvidia_smi(&[
        &format!("--query-gpu={}", query.join(",")),
        "--format=csv,noheader,nounits",
    ])
    .await?;
    Some(parse_gpu(text.lines().next()?, fields))
}

impl Sampler {
    /// CPU, memory and, with the GPU backend, GPU use. What cannot be read is null.
    pub async fn sample(&mut self, gpu: bool) -> Value {
        if self.taken.is_some_and(|t| t.elapsed() < SAMPLE_AGE) {
            return self.value.clone();
        }
        let now = Instant::now();
        let usage = cpu_usage();
        let cores = match (self.cpu, usage) {
            (Some((before, at)), Some(after)) => {
                Some(after.saturating_sub(before) as f64 / (now - at).as_micros().max(1) as f64)
            }
            _ => None,
        };
        self.cpu = usage.map(|u| (u, now));
        let gpu = match gpu {
            true => match query_gpu(&GPU_FIELDS).await {
                Some(v) => Some(v),
                None => query_gpu(&GPU_FIELDS[..5]).await,
            },
            false => None,
        };
        self.value = json!({
            "cpuCores": cores,
            "cpuLimitCores": cpu_limit(),
            "memoryBytes": read_number("/sys/fs/cgroup/memory.current"),
            "memoryLimitBytes": read_number("/sys/fs/cgroup/memory.max"),
            "gpu": gpu,
        });
        self.taken = Some(now);
        self.value.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_the_splice_direction() {
        assert_eq!(
            splice_peer("srt://r:1?streamid=%23!%3A%3Ar%3Da%2Cm%3Dpublish&latency=1").unwrap(),
            "srt://r:1?streamid=%23!%3A%3Ar%3Da%2Cm%3Drequest&latency=1"
        );
        assert_eq!(
            splice_peer("srt://r:1?streamid=#!::r=a,m=request").unwrap(),
            "srt://r:1?streamid=#!::r=a,m=publish"
        );
        assert_eq!(splice_peer("srt://host:1234"), None);
        assert_eq!(splice_peer("rtmp://host/app/m=publish"), None);
    }

    #[test]
    fn reads_nvidia_smi_output() {
        let gpu = parse_gpu("Tesla T4, 12, 400, 15360, 41, [N/A], 3", &GPU_FIELDS);
        assert_eq!(gpu["name"], "Tesla T4");
        assert_eq!(gpu["gpuPercent"], 12.0);
        assert_eq!(gpu["encoderPercent"], Value::Null);
        assert_eq!(gpu["decoderPercent"], 3.0);
    }

    #[test]
    fn repeated_messages_are_counted() {
        remember("warning", "same".into());
        remember("warning", "same".into());
        let log = log();
        let entry = log
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["message"] == "same");
        assert_eq!(entry.unwrap()["count"], 2);
    }
}
