use std::path::PathBuf;
use std::time::Duration;

/// Server configuration, normally from environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// Shared secret clients must send as `Authorization: Bearer <token>`
    /// (or `X-API-Key`).
    pub token: String,
    /// Bind address, e.g. `0.0.0.0:8080`.
    pub bind: String,
    /// Maximum total upload size per request, in bytes.
    pub max_upload_bytes: usize,
    /// Maximum simultaneous jobs; further requests get HTTP 429.
    pub max_concurrent: usize,
    /// Kill a job after this long (all of its commands together).
    pub job_timeout: Duration,
    /// Directory under which per-request work directories are created.
    pub temp_root: PathBuf,
    /// FFmpeg binary (on PATH in the container image).
    pub ffmpeg_bin: PathBuf,
    /// FFprobe binary (on PATH in the container image).
    pub ffprobe_bin: PathBuf,
}

impl Config {
    /// Builds the configuration from environment variables.
    ///
    /// `CONVERTER_TOKEN` is required unless `CONVERTER_ALLOW_INSECURE=1`.
    pub fn from_env() -> Result<Config, String> {
        let token = std::env::var("CONVERTER_TOKEN").unwrap_or_default();
        let allow_insecure = std::env::var("CONVERTER_ALLOW_INSECURE").as_deref() == Ok("1");
        if token.is_empty() && !allow_insecure {
            return Err(
                "CONVERTER_TOKEN is not set (or set CONVERTER_ALLOW_INSECURE=1 to run without auth)"
                    .to_string(),
            );
        }
        let parse_usize = |name: &str, default: usize| -> Result<usize, String> {
            match std::env::var(name) {
                Ok(v) => v
                    .parse()
                    .map_err(|_| format!("{name} must be a number, got {v:?}")),
                Err(_) => Ok(default),
            }
        };
        Ok(Config {
            token,
            bind: std::env::var("BIND").unwrap_or_else(|_err| "0.0.0.0:8080".to_string()),
            max_upload_bytes: parse_usize("MAX_UPLOAD_BYTES", 512 * 1024 * 1024)?,
            max_concurrent: parse_usize("MAX_CONCURRENT", 2)?,
            job_timeout: Duration::from_secs(parse_usize("JOB_TIMEOUT_SECS", 1800)? as u64),
            temp_root: std::env::var("TEMP_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_err| PathBuf::from("/tmp/ffmpeg-http")),
            ffmpeg_bin: std::env::var("FFMPEG_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|_err| PathBuf::from("ffmpeg")),
            ffprobe_bin: std::env::var("FFPROBE_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|_err| PathBuf::from("ffprobe")),
        })
    }
}
