//! Configuration from environment variables. URLs may carry passphrases and are never logged.

use anyhow::{bail, Context, Result};

pub const MAX_OUTPUTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub struct OutputConfig {
    pub name: String,
    pub url: String,
    pub size: Size,
    pub bitrate_kbps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Backend {
    Auto,
    Nvidia,
    Cpu,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GraphicsSource {
    Cef,
    Test,
    Off,
}

#[derive(Clone)]
pub struct Config {
    pub input_url: String,
    pub input_buffer_ms: u64,
    /// Log measurements this often. 0 is off.
    pub stats_interval_seconds: u32,
    pub size: Size,
    pub fps: u32,
    pub gop_seconds: u32,
    pub audio_bitrate_kbps: u32,
    pub outputs: Vec<OutputConfig>,
    pub backend: Backend,
    pub graphics: GraphicsSource,
    pub http_port: u16,
    pub renderer_port: u16,
    pub control_token: Option<String>,
    pub web_dir: String,
    pub initial_template: Option<String>,
    pub initial_data: serde_json::Value,
    pub allowed_template_origins: Vec<String>,
}

pub fn parse_size(s: &str) -> Result<Size> {
    let (w, h) = s.split_once('x').context("size must be WIDTHxHEIGHT")?;
    let size = Size {
        width: w.parse()?,
        height: h.parse()?,
    };
    let ok = |v: u32, max: u32| v >= 64 && v <= max && v % 2 == 0;
    if !ok(size.width, 4096) || !ok(size.height, 4096) {
        bail!("size must be even and between 64 and 4096");
    }
    Ok(size)
}

/// `WIDTHxHEIGHT@FPS`
fn parse_format(s: &str) -> Result<(Size, u32)> {
    let (size, fps) = s
        .split_once('@')
        .context("VIDEO_FORMAT must be WIDTHxHEIGHT@FPS")?;
    let fps: u32 = fps.parse()?;
    if !(1..=60).contains(&fps) {
        bail!("frame rate must be 1..=60");
    }
    Ok((parse_size(size)?, fps))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let var = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let num = |k: &str, default: u32| -> Result<u32> {
            match var(k) {
                Some(v) => v.parse().with_context(|| format!("{k} must be a number")),
                None => Ok(default),
            }
        };

        let input_url = var("INPUT_URL").context("INPUT_URL is required")?;
        if !["srt://", "rtmp://", "rtmps://", "test://"]
            .iter()
            .any(|p| input_url.starts_with(p))
        {
            bail!("INPUT_URL must start with srt://, rtmp://, rtmps:// or test://");
        }
        let (size, fps) =
            parse_format(&var("VIDEO_FORMAT").unwrap_or_else(|| "1920x1080@50".into()))?;

        let mut outputs = Vec::new();
        for n in 1..=MAX_OUTPUTS {
            let Some(url) = var(&format!("OUTPUT{n}_URL")) else {
                continue;
            };
            if !url.starts_with("srt://") {
                bail!("OUTPUT{n}_URL must start with srt://");
            }
            let out_size = match var(&format!("OUTPUT{n}_SIZE")) {
                Some(s) => parse_size(&s).with_context(|| format!("OUTPUT{n}_SIZE"))?,
                None => size,
            };
            outputs.push(OutputConfig {
                name: format!("output{n}"),
                url,
                size: out_size,
                bitrate_kbps: num(&format!("OUTPUT{n}_BITRATE_KBPS"), 6000)?,
            });
        }
        if outputs.is_empty() {
            bail!("at least one OUTPUTn_URL is required");
        }

        let backend = match var("VIDEO_BACKEND").as_deref() {
            None | Some("auto") => Backend::Auto,
            Some("nvidia") => Backend::Nvidia,
            Some("cpu") => Backend::Cpu,
            Some(_) => bail!("VIDEO_BACKEND must be auto, nvidia or cpu"),
        };
        let graphics = match var("GRAPHICS_SOURCE").as_deref() {
            None | Some("cef") => GraphicsSource::Cef,
            Some("test") => GraphicsSource::Test,
            Some("off") => GraphicsSource::Off,
            Some(_) => bail!("GRAPHICS_SOURCE must be cef, test or off"),
        };
        let initial_data = match var("GRAPHICS_DATA") {
            Some(v) => serde_json::from_str(&v).context("GRAPHICS_DATA must be JSON")?,
            None => serde_json::json!({}),
        };

        Ok(Self {
            input_url,
            input_buffer_ms: num("INPUT_BUFFER_MS", 400)? as u64,
            stats_interval_seconds: num("STATS_INTERVAL_SECONDS", 30)?,
            size,
            fps,
            gop_seconds: num("GOP_SECONDS", 2)?.max(1),
            audio_bitrate_kbps: num("AUDIO_BITRATE_KBPS", 128)?,
            outputs,
            backend,
            graphics,
            http_port: num("HTTP_PORT", 8080)?.try_into().context("HTTP_PORT")?,
            renderer_port: num("RENDERER_PORT", 8090)?
                .try_into()
                .context("RENDERER_PORT")?,
            control_token: var("CONTROL_API_TOKEN"),
            web_dir: var("WEB_DIR").unwrap_or_else(|| "web".into()),
            initial_template: var("GRAPHICS_TEMPLATE"),
            initial_data,
            allowed_template_origins: var("GRAPHICS_ALLOWED_ORIGINS")
                .map(|v| {
                    v.split(',')
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &[(&str, &str)]) -> Result<Config> {
        Config::from_lookup(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn outputs_default_to_program_size() {
        let c = cfg(&[
            ("INPUT_URL", "test://"),
            ("OUTPUT1_URL", "srt://a:1"),
            ("OUTPUT3_URL", "srt://b:2"),
            ("OUTPUT3_SIZE", "1280x720"),
        ])
        .unwrap();
        assert_eq!(c.outputs.len(), 2);
        assert_eq!(c.outputs[0].size, c.size);
        assert_eq!(
            c.outputs[1].size,
            Size {
                width: 1280,
                height: 720
            }
        );
        assert_eq!(c.outputs[1].name, "output3");
    }

    #[test]
    fn rejects_bad_config() {
        assert!(cfg(&[("INPUT_URL", "test://")]).is_err());
        assert!(cfg(&[
            ("INPUT_URL", "file:///etc/passwd"),
            ("OUTPUT1_URL", "srt://a:1")
        ])
        .is_err());
        assert!(cfg(&[("INPUT_URL", "test://"), ("OUTPUT1_URL", "udp://a:1")]).is_err());
        assert!(parse_size("1281x720").is_err());
    }
}
