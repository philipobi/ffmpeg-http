//! Running one job: write uploaded inputs to a per-job directory, execute the
//! client's FFmpeg argv lists sequentially inside it, and collect the outputs.
//!
//! The client supplies argv verbatim (this is a generic FFmpeg wrapper, not a
//! preset converter). Commands are exec'd directly — never through a shell —
//! with the job directory as cwd. A bearer-token holder can therefore use any
//! FFmpeg feature, including reading URLs/absolute paths *inside* the
//! container; that trust level is deliberate and documented. Outputs are only
//! ever collected from the job directory itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use tokio::process::Command;

use crate::config::Config;

/// Bounds on a single request's command lists.
pub const MAX_COMMANDS: usize = 16;
pub const MAX_ARGV_PER_COMMAND: usize = 256;
pub const MAX_ARG_BYTES: usize = 4096;
pub const MAX_DECLARED_OUTPUTS: usize = 64;

/// JSON part of `POST /v1/process`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRequest {
    /// FFmpeg argument lists (without the `ffmpeg` program name), run
    /// sequentially in the job directory.
    pub commands: Vec<Vec<String>>,
    /// Output filenames to return. When omitted, every non-input file the
    /// commands produced in the job directory is returned.
    #[serde(default)]
    pub outputs: Option<Vec<String>>,
}

/// One uploaded input file, already read into memory under the size cap.
pub struct InputFile {
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// One produced output file.
pub struct OutputFile {
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// A job failure carrying the HTTP status it maps to.
#[derive(Debug)]
pub struct JobError {
    pub status: u16,
    pub message: String,
}

impl JobError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        JobError {
            status: 400,
            message: message.into(),
        }
    }
    pub fn unprocessable(message: impl Into<String>) -> Self {
        JobError {
            status: 422,
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        JobError {
            status: 500,
            message: message.into(),
        }
    }
}

type JobResult<T> = Result<T, JobError>;

/// Validates the JSON part of a process request (not the uploaded files).
pub fn validate(req: &ProcessRequest) -> JobResult<()> {
    if req.commands.is_empty() {
        return Err(JobError::bad_request("commands must not be empty"));
    }
    if req.commands.len() > MAX_COMMANDS {
        return Err(JobError::bad_request(format!(
            "too many commands: {} (max {MAX_COMMANDS})",
            req.commands.len()
        )));
    }
    for (i, argv) in req.commands.iter().enumerate() {
        if argv.is_empty() {
            return Err(JobError::bad_request(format!("command {} is empty", i + 1)));
        }
        if argv.len() > MAX_ARGV_PER_COMMAND {
            return Err(JobError::bad_request(format!(
                "command {} has {} arguments (max {MAX_ARGV_PER_COMMAND})",
                i + 1,
                argv.len()
            )));
        }
        for arg in argv {
            if arg.contains('\0') {
                return Err(JobError::bad_request(format!(
                    "command {} contains a NUL byte in an argument",
                    i + 1
                )));
            }
            if arg.len() > MAX_ARG_BYTES {
                return Err(JobError::bad_request(format!(
                    "command {} has an argument over {MAX_ARG_BYTES} bytes",
                    i + 1
                )));
            }
        }
    }
    if let Some(outputs) = &req.outputs {
        if outputs.is_empty() {
            return Err(JobError::bad_request("outputs must not be empty when given"));
        }
        if outputs.len() > MAX_DECLARED_OUTPUTS {
            return Err(JobError::bad_request(format!(
                "too many declared outputs: {} (max {MAX_DECLARED_OUTPUTS})",
                outputs.len()
            )));
        }
        for name in outputs {
            if !is_plain_filename(name) {
                return Err(JobError::bad_request(format!(
                    "declared output {name:?} must be a plain filename"
                )));
            }
        }
    }
    Ok(())
}

fn is_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Sanitizes an upload filename into a name safe for use inside the job dir.
/// Returns `(stem, ext)` cleaned of anything but `[A-Za-z0-9._-]`; the caller
/// recombines them. Used for temp input names (FFmpeg sniffs content anyway,
/// but the extension often selects the input format).
pub fn sanitize_filename(name: &str) -> (String, String) {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (stem, ext) = match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 10 => {
            (stem.to_string(), ext.to_ascii_lowercase())
        }
        _ => (base.to_string(), "bin".to_string()),
    };
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
            .trim_matches('.')
            .to_string()
    };
    let stem = clean(&stem);
    let ext = clean(&ext);
    (
        if stem.is_empty() {
            "input".to_string()
        } else {
            stem
        },
        if ext.is_empty() {
            "bin".to_string()
        } else {
            ext
        },
    )
}

/// Runs the process job end to end and returns the output files.
pub async fn run_process(
    cfg: &Config,
    counter: &AtomicU64,
    inputs: Vec<InputFile>,
    req: &ProcessRequest,
) -> JobResult<Vec<OutputFile>> {
    let work = job_dir(cfg, counter);
    let result = run_process_in(cfg, &work, inputs, req).await;
    let _ = tokio::fs::remove_dir_all(&work).await;
    result
}

async fn run_process_in(
    cfg: &Config,
    work: &Path,
    inputs: Vec<InputFile>,
    req: &ProcessRequest,
) -> JobResult<Vec<OutputFile>> {
    tokio::fs::create_dir_all(work)
        .await
        .map_err(|e| JobError::internal(format!("temp dir: {e}")))?;
    let mut input_names: Vec<String> = Vec::new();
    for input in &inputs {
        tokio::fs::write(work.join(&input.filename), &input.bytes)
            .await
            .map_err(|e| JobError::internal(format!("write input {}: {e}", input.filename)))?;
        input_names.push(input.filename.clone());
    }

    let run = run_commands(cfg, work, &req.commands);
    let outcomes = tokio::time::timeout(cfg.job_timeout, run).await;
    match outcomes {
        Err(_) => {
            return Err(JobError {
                status: 504,
                message: "job timed out".to_string(),
            })
        }
        Ok(Err(e)) => return Err(e),
        Ok(Ok(())) => {}
    }
    collect_outputs(work, &input_names, req.outputs.as_deref()).await
}

async fn run_commands(cfg: &Config, work: &Path, commands: &[Vec<String>]) -> JobResult<()> {
    for (i, argv) in commands.iter().enumerate() {
        let mut cmd = Command::new(&cfg.ffmpeg_bin);
        cmd.arg("-hide_banner");
        cmd.args(argv.iter().filter(|a| a.as_str() != "-hide_banner"));
        cmd.current_dir(work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let out = cmd
            .output()
            .await
            .map_err(|e| JobError::internal(format!("running ffmpeg failed: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail: String = stderr
                .chars()
                .rev()
                .take(2000)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            return Err(JobError::internal(format!(
                "ffmpeg command {} failed ({}): {}",
                i + 1,
                out.status,
                tail.trim()
            )));
        }
    }
    Ok(())
}

async fn collect_outputs(
    work: &Path,
    input_names: &[String],
    declared: Option<&[String]>,
) -> JobResult<Vec<OutputFile>> {
    let names: Vec<String> = match declared {
        Some(declared) => declared.to_vec(),
        None => {
            let mut entries = tokio::fs::read_dir(work)
                .await
                .map_err(|e| JobError::internal(format!("reading job dir: {e}")))?;
            let mut found = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                let is_file = entry
                    .file_type()
                    .await
                    .map(|t| t.is_file())
                    .unwrap_or(false);
                if !is_file {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if !input_names.iter().any(|n| n == &name) {
                    found.push(name);
                }
            }
            found.sort();
            found
        }
    };
    if names.is_empty() {
        return Err(JobError::internal("ffmpeg produced no output files"));
    }
    let mut outputs = Vec::new();
    for name in names {
        let path: PathBuf = work.join(&name);
        let bytes = tokio::fs::read(&path).await.map_err(|e| {
            JobError::internal(format!("reading output {name}: {e}"))
        })?;
        if bytes.is_empty() {
            return Err(JobError::internal(format!("output {name} is empty")));
        }
        outputs.push(OutputFile {
            filename: name,
            bytes,
        });
    }
    Ok(outputs)
}

/// Runs ffprobe over one uploaded file and returns its JSON stdout verbatim.
pub async fn run_probe(
    cfg: &Config,
    counter: &AtomicU64,
    filename: &str,
    bytes: &[u8],
) -> JobResult<Vec<u8>> {
    let work = job_dir(cfg, counter);
    let result = run_probe_in(cfg, &work, filename, bytes).await;
    let _ = tokio::fs::remove_dir_all(&work).await;
    result
}

async fn run_probe_in(
    cfg: &Config,
    work: &Path,
    filename: &str,
    bytes: &[u8],
) -> JobResult<Vec<u8>> {
    tokio::fs::create_dir_all(work)
        .await
        .map_err(|e| JobError::internal(format!("temp dir: {e}")))?;
    let input = work.join(filename);
    tokio::fs::write(&input, bytes)
        .await
        .map_err(|e| JobError::internal(format!("write input: {e}")))?;
    let mut cmd = Command::new(&cfg.ffprobe_bin);
    cmd.args([
        "-show_format",
        "-show_streams",
        "-show_chapters",
        "-of",
        "json",
    ])
    .arg(&input)
    .current_dir(work)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let outcome = tokio::time::timeout(cfg.job_timeout, cmd.output()).await;
    let out = match outcome {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(JobError::internal(format!("running ffprobe failed: {e}"))),
        Err(_) => {
            return Err(JobError {
                status: 504,
                message: "probe timed out".to_string(),
            })
        }
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(2000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return Err(JobError::unprocessable(format!(
            "ffprobe failed ({}): {}",
            out.status,
            tail.trim()
        )));
    }
    if out.stdout.is_empty() {
        return Err(JobError::unprocessable("ffprobe produced no output"));
    }
    Ok(out.stdout)
}

fn job_dir(cfg: &Config, counter: &AtomicU64) -> PathBuf {
    cfg.temp_root
        .join(format!("job-{}", counter.fetch_add(1, Ordering::Relaxed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_commands() {
        let ok = ProcessRequest {
            commands: vec![vec!["-i".into(), "a.mp4".into(), "b.mp4".into()]],
            outputs: Some(vec!["b.mp4".into()]),
        };
        assert!(validate(&ok).is_ok());

        let empty = ProcessRequest {
            commands: vec![],
            outputs: None,
        };
        assert_eq!(validate(&empty).unwrap_err().status, 400);

        let empty_argv = ProcessRequest {
            commands: vec![vec![]],
            outputs: None,
        };
        assert_eq!(validate(&empty_argv).unwrap_err().status, 400);

        let nul = ProcessRequest {
            commands: vec![vec!["-i".into(), "a\0b".into()]],
            outputs: None,
        };
        assert_eq!(validate(&nul).unwrap_err().status, 400);

        let bad_output = ProcessRequest {
            commands: vec![vec!["-i".into(), "a.mp4".into(), "b.mp4".into()]],
            outputs: Some(vec!["../escape.mp4".into()]),
        };
        assert_eq!(validate(&bad_output).unwrap_err().status, 400);
    }

    #[test]
    fn filenames_are_sanitized() {
        let pair = sanitize_filename;
        let expected = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(pair("My Song!.M4A"), expected("My_Song_", "m4a"));
        assert_eq!(pair("../../etc/passwd"), expected("passwd", "bin"));
        assert_eq!(pair("noext"), expected("noext", "bin"));
        assert_eq!(pair(""), expected("input", "bin"));
    }
}
