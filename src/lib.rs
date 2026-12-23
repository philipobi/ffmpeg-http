//! A thin, generic HTTP wrapper around FFmpeg and FFprobe.
//!
//! `POST /v1/process` accepts input files as multipart form parts plus a JSON
//! part holding FFmpeg argv lists (`commands`) and optional declared
//! `outputs`; the commands run sequentially in a per-job directory and the
//! produced files come back in the response (inline for one file, zip for
//! several). `POST /probe` runs ffprobe over a raw uploaded file and returns
//! its JSON. `GET /capabilities` dumps what the shipped binaries support,
//! parsed from `ffmpeg -h full` and the `ffmpeg -<list>` outputs at runtime.
//! `GET /health` reports readiness and free job slots. Authentication is a
//! shared bearer token, and a token holder is trusted to run arbitrary FFmpeg
//! argv inside the container (see [`job`] module docs).
//!
//! In production this runs inside a container derived from
//! `ghcr.io/linuxserver/ffmpeg` (pinned by digest in the Dockerfile), so the
//! FFmpeg version is identical on every machine that serves jobs.

use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::{OnceCell, Semaphore};

pub mod capabilities;
pub mod config;
pub mod job;

pub use capabilities::{build_capabilities, Capabilities};
pub use config::Config;
pub use job::{ProcessRequest, MAX_ARG_BYTES};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Upper bound on the JSON `request` multipart part.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
struct AppState {
    cfg: Config,
    slots: Arc<Semaphore>,
    counter: Arc<AtomicU64>,
    ffmpeg_version: Arc<OnceCell<String>>,
    ffprobe_version: Arc<OnceCell<String>>,
    capabilities: Arc<OnceCell<Capabilities>>,
}

/// Builds the HTTP router.
pub fn build_app(cfg: Config) -> Router {
    let slots = Arc::new(Semaphore::new(cfg.max_concurrent.max(1)));
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/capabilities", get(capabilities))
        // Axum's DefaultBodyLimit (2 MiB) otherwise truncates the multipart
        // stream mid-part and multer reports a generic parse error. Upload
        // size is enforced by our own budget in the handlers instead.
        .route(
            "/v1/process",
            post(process).layer(DefaultBodyLimit::disable()),
        )
        .route("/probe", post(probe))
        .with_state(AppState {
            cfg,
            slots,
            counter: Arc::new(AtomicU64::new(0)),
            ffmpeg_version: Arc::new(OnceCell::new()),
            ffprobe_version: Arc::new(OnceCell::new()),
            capabilities: Arc::new(OnceCell::new()),
        })
}

/// Serves the API on `cfg.bind` until killed.
pub async fn run(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let bind = cfg.bind.clone();
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    eprintln!("ffmpeg-http {VERSION} listening on {bind}");
    axum::serve(listener, build_app(cfg)).await?;
    Ok(())
}

async fn index() -> Response {
    Json(json!({
        "service": "ffmpeg-http",
        "version": VERSION,
        "endpoints": {
            "health": "GET /health",
            "capabilities": "GET /capabilities (options/codecs/formats/filters supported by the shipped ffmpeg)",
            "process": "POST /v1/process (multipart: file parts + JSON 'request' part with commands/outputs, Bearer auth)",
            "probe": "POST /probe (raw file body, Bearer auth) -> ffprobe JSON",
        },
    }))
    .into_response()
}

async fn version_line(cell: &OnceCell<String>, bin: &Path) -> String {
    cell.get_or_init(|| async {
        run_capture(bin, &["-version"])
            .await
            .and_then(|out| out.lines().next().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string())
    })
    .await
    .clone()
}

async fn health(State(state): State<AppState>) -> Response {
    let ffmpeg = version_line(&state.ffmpeg_version, &state.cfg.ffmpeg_bin).await;
    let ffprobe = version_line(&state.ffprobe_version, &state.cfg.ffprobe_bin).await;
    Json(json!({
        "status": "ok",
        "version": VERSION,
        "ffmpeg": ffmpeg,
        "ffprobe": ffprobe,
        "free_slots": state.slots.available_permits(),
    }))
    .into_response()
}

async fn capabilities(State(state): State<AppState>) -> Response {
    let caps = state
        .capabilities
        .get_or_init(|| async { build_capabilities(&state.cfg.ffmpeg_bin).await })
        .await;
    Json(caps).into_response()
}

async fn run_capture(program: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn authorized(cfg: &Config, headers: &HeaderMap) -> bool {
    if cfg.token.is_empty() {
        return true;
    }
    let presented = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));
    presented == Some(cfg.token.as_str())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn job_error_response(err: job::JobError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_error(status, &err.message)
}

/// Tries to take a job slot; on saturation returns the 429 response.
fn try_slot(state: &AppState) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    match state.slots.clone().try_acquire_owned() {
        Ok(p) => Ok(p),
        Err(_) => {
            let mut resp = json_error(StatusCode::TOO_MANY_REQUESTS, "job slots full");
            resp.headers_mut()
                .insert("retry-after", HeaderValue::from_static("5"));
            Err(resp)
        }
    }
}

/// Reads one multipart field with a running byte budget.
async fn read_field_capped(
    mut field: axum::extract::multipart::Field<'_>,
    budget: &mut usize,
) -> Result<Vec<u8>, Response> {
    let mut bytes = Vec::new();
    loop {
        let chunk = match field.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("reading upload failed: {e}"),
                ))
            }
        };
        if chunk.len() > *budget {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload exceeds size limit",
            ));
        }
        *budget -= chunk.len();
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn process(State(state): State<AppState>, headers: HeaderMap, mut multipart: Multipart) -> Response {
    if !authorized(&state.cfg, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "missing or invalid token");
    }
    // Saturated servers reject immediately so callers can fall back elsewhere
    // instead of queueing behind a long encode.
    let _permit = match try_slot(&state) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let mut budget = state.cfg.max_upload_bytes;
    let mut inputs: Vec<job::InputFile> = Vec::new();
    let mut request: Option<ProcessRequest> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("invalid multipart body: {e}"),
                )
            }
        };
        let name = field.name().unwrap_or_default().to_string();
        if name == "request" {
            if request.is_some() {
                return json_error(StatusCode::BAD_REQUEST, "duplicate 'request' part");
            }
            let mut req_budget = MAX_REQUEST_BYTES;
            let raw = match read_field_capped(field, &mut req_budget).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            let parsed: ProcessRequest = match serde_json::from_slice(&raw) {
                Ok(p) => p,
                Err(e) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        &format!("invalid 'request' JSON: {e}"),
                    )
                }
            };
            if let Err(e) = job::validate(&parsed) {
                return job_error_response(e);
            }
            request = Some(parsed);
        } else {
            let filename = match field.file_name().map(str::to_string) {
                Some(f) => f,
                None => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        &format!("file part {name:?} has no filename"),
                    )
                }
            };
            let (stem, ext) = job::sanitize_filename(&filename);
            let stored = format!("{stem}.{ext}");
            if inputs.iter().any(|i| i.filename == stored) {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("duplicate input filename {stored:?}"),
                );
            }
            let bytes = match read_field_capped(field, &mut budget).await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            if bytes.is_empty() {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("empty upload for {stored:?}"),
                );
            }
            inputs.push(job::InputFile {
                filename: stored,
                bytes,
            });
        }
    }
    let request = match request {
        Some(r) => r,
        None => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "missing 'request' part (JSON with commands/outputs)",
            )
        }
    };

    match job::run_process(&state.cfg, &state.counter, inputs, &request).await {
        Ok(outputs) => outputs_response(outputs),
        Err(e) => job_error_response(e),
    }
}

fn outputs_response(outputs: Vec<job::OutputFile>) -> Response {
    if outputs.len() == 1 {
        let out = &outputs[0];
        let mut resp = (StatusCode::OK, Body::from(out.bytes.clone())).into_response();
        resp.headers_mut().insert(
            "content-type",
            HeaderValue::from_str(content_type_for(&out.filename))
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        if let Ok(value) = HeaderValue::from_str(&out.filename) {
            resp.headers_mut().insert("x-output-filename", value);
        }
        return resp;
    }
    match zip_outputs(&outputs) {
        Ok(bytes) => {
            let mut resp = (StatusCode::OK, Body::from(bytes)).into_response();
            resp.headers_mut().insert(
                "content-type",
                HeaderValue::from_static("application/zip"),
            );
            resp.headers_mut()
                .insert("x-output-filename", HeaderValue::from_static("outputs.zip"));
            resp
        }
        Err(e) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("zipping outputs failed: {e}"),
        ),
    }
}

fn zip_outputs(outputs: &[job::OutputFile]) -> Result<Vec<u8>, zip::result::ZipError> {
    use std::io::Cursor;
    let mut cursor = Cursor::new(Vec::new());
    {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for out in outputs {
            writer.start_file(&out.filename, options)?;
            writer.write_all(&out.bytes)?;
        }
        writer.finish()?;
    }
    Ok(cursor.into_inner())
}

/// Minimal extension → content-type table for inline single-file responses.
fn content_type_for(filename: &str) -> &'static str {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "gif" => "image/gif",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

async fn probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut req: axum::extract::Request<Body>,
) -> Response {
    if !authorized(&state.cfg, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "missing or invalid token");
    }
    let _permit = match try_slot(&state) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let filename = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("input");
    let (stem, ext) = job::sanitize_filename(filename);
    if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > state.cfg.max_upload_bytes {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!(
                    "upload of {len} bytes exceeds limit {}",
                    state.cfg.max_upload_bytes
                ),
            );
        }
    }
    let body = std::mem::replace(req.body_mut(), Body::empty());
    let bytes = match axum::body::to_bytes(body, state.cfg.max_upload_bytes).await {
        Ok(b) => b,
        Err(err) => {
            let text = err.to_string();
            let status = if text.contains("length limit") || text.contains("too large") {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return json_error(status, &format!("reading upload failed: {err}"));
        }
    };
    if bytes.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "empty upload");
    }
    let stored = format!("{stem}.{ext}");
    match job::run_probe(&state.cfg, &state.counter, &stored, &bytes).await {
        Ok(out) => {
            let mut resp = (StatusCode::OK, Body::from(out)).into_response();
            resp.headers_mut().insert(
                "content-type",
                HeaderValue::from_static("application/json"),
            );
            resp
        }
        Err(e) => job_error_response(e),
    }
}

/// Kept for callers that prefer a header map; also documents the accepted
/// header names in one place.
pub fn accepted_headers() -> std::collections::HashMap<&'static str, &'static str> {
    std::collections::HashMap::from([
        ("Authorization", "Bearer <token>"),
        ("X-Api-Key", "<token> (alternative to Authorization)"),
        ("X-Filename", "original upload filename, e.g. track.m4a (used by /probe)"),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_cover_common_media() {
        assert_eq!(content_type_for("song.flac"), "audio/flac");
        assert_eq!(content_type_for("clip.MP4"), "video/mp4");
        assert_eq!(content_type_for("mystery.xyz"), "application/octet-stream");
    }

}
