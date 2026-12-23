//! End-to-end tests against a real listening server with fake `ffmpeg`/
//! `ffprobe` scripts standing in for the binaries. The fake ffmpeg copies the
//! `-i` input to the last argument (the output), answers `-version`/`-h`/list
//! queries from canned text, and logs every invocation's argv (one argument
//! per line, `---` separator) to `argv.log` next to itself.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ffmpeg_http::{build_app, Config};

// Canned `ffmpeg -h full` sample in FFmpeg's print formats (see
// src/capabilities.rs). Written verbatim into the fake script below.
const HELP_FULL: &str = r#"ffmpeg version fake-1.0 Copyright (c) 2000-2024 the FFmpeg developers
Usage: ffmpeg [options] [[infile options] -i infile]... {[outfile options] outfile}...

Print help / information / capabilities:
-licence             show license
-version              Show version

Per-file options (input and output):
-f <fmt>             force container format (auto-detected otherwise)
-y                   overwrite output files

Per-stream options:
-c[:<stream_spec>] <codec>  select encoder/decoder ('copy' to copy stream without reencoding)

AVCodecContext AVOptions:
  -b <int>           EDV........ set bit rate (from 0 to INT_MAX) (default 0)
  -flags <flags>     EDV........ generic flags (default 0)
     +global_header  4194304 .....
   filt <flags>      F.V....... filtering-only sample (default 0)
"#;

const ENCODERS: &str = r#"Encoders:
 V..... = Video
 A..... = Audio
 ------
 V..... libx264              libx264 H.264 (codec h264)
 A..... libmp3lame           MP3 (codec mp3)
"#;

const DECODERS: &str = r#"Decoders:
 V..... = Video
 A..... = Audio
 ------
 V..... h264                 H.264
 A..... mp3                   MP3
"#;

const MUXERS: &str = r#"Formats:
 E = muxer
 ------
  mp4                  MP4 (muxing)
  flac                 FLAC (muxing)
"#;

const DEMUXERS: &str = r#"Formats:
 D = demuxer
 ------
  mp4                  MP4 (demuxing)
  flac                 FLAC (demuxing)
"#;

const FILTERS: &str = r#"Filters:
  T.. = Timeline support
 ------
  scale               Video:.|A
  aformat             Audio:.|A
"#;

// FFmpeg 9.x prints -bsfs/-protocols without a legend separator.
const BSFS: &str = r#"Bitstream filters:
aac_adtstoasc
h264_mp4toannexb
"#;

const PROTOCOLS: &str = r#"Supported file protocols:
Input:
  async
  file
Output:
  file
  http  Hypertext Transfer Protocol
"#;

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = dir.join(name);
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn fake_ffmpeg(dir: &Path) -> PathBuf {
    let body = format!(
        "#!/bin/sh\n\
         d=$(dirname \"$0\")\n\
         printf '%s\\n' \"$@\" > \"$d/argv.log\"\n\
         printf '%s\\n' '---' >> \"$d/argv.log\"\n\
         case \"$1 $2\" in\n\
           \"-version \") echo \"ffmpeg version fake-1.0\"; exit 0;;\n\
           \"-h full\") cat <<'EOF_HELP'\n{HELP_FULL}EOF_HELP\n exit 0;;\n\
           \"-encoders \") cat <<'EOF_ENC'\n{ENCODERS}EOF_ENC\n exit 0;;\n\
           \"-decoders \") cat <<'EOF_DEC'\n{DECODERS}EOF_DEC\n exit 0;;\n\
           \"-muxers \") cat <<'EOF_MUX'\n{MUXERS}EOF_MUX\n exit 0;;\n\
           \"-demuxers \") cat <<'EOF_DEMUX'\n{DEMUXERS}EOF_DEMUX\n exit 0;;\n\
           \"-filters \") cat <<'EOF_FILT'\n{FILTERS}EOF_FILT\n exit 0;;\n\
           \"-bsfs \") cat <<'EOF_BSF'\n{BSFS}EOF_BSF\n exit 0;;\n\
           \"-protocols \") cat <<'EOF_PROTO'\n{PROTOCOLS}EOF_PROTO\n exit 0;;\n\
         esac\n\
         if [ \"$1\" = \"-version\" ]; then echo \"ffmpeg version fake-1.0\"; exit 0; fi\n\
         inp=\"\"; out=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             -i) inp=\"$2\"; shift 2;;\n\
             *) out=\"$1\"; shift;;\n\
           esac\n\
         done\n\
         cp \"$inp\" \"$out\"\n"
    );
    write_script(dir, "ffmpeg", &body)
}

fn fake_ffprobe(dir: &Path) -> PathBuf {
    write_script(
        dir,
        "ffprobe",
        "#!/bin/sh\n\
         if [ \"$1\" = \"-version\" ]; then echo \"ffprobe version fake-1.0\"; exit 0; fi\n\
         echo '{\"streams\":[{\"codec_name\":\"mp3\"}],\"format\":{\"format_name\":\"mp3\"}}'\n",
    )
}

async fn start() -> (String, tempfile::TempDir) {
    start_with_limit(1024 * 1024).await
}

async fn start_with_limit(max_upload_bytes: usize) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        token: "secret".to_string(),
        bind: "127.0.0.1:0".to_string(),
        max_upload_bytes,
        max_concurrent: 1,
        job_timeout: Duration::from_secs(30),
        temp_root: dir.path().join("work"),
        ffmpeg_bin: fake_ffmpeg(dir.path()),
        ffprobe_bin: fake_ffprobe(dir.path()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_app(cfg)).await;
    });
    (format!("http://{addr}"), dir)
}

fn argv_log(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("argv.log")).unwrap_or_default()
}

/// Builds a multipart process request: one file part + the JSON request part.
fn process_body(filename: &str, bytes: &[u8], request_json: &str) -> (String, Vec<u8>) {
    let boundary = "ffmpeg-http-test-boundary";
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{request_json}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn health_reports_slots_and_versions() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["free_slots"], 1);
    assert!(body["ffmpeg"].as_str().unwrap().contains("fake-1.0"));
    assert!(body["ffprobe"].as_str().unwrap().contains("fake-1.0"));
}

#[tokio::test]
async fn process_requires_token() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let (ct, body) = process_body(
        "song.m4a",
        b"snd",
        r#"{"commands":[["-i","song.m4a","out.flac"]]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn process_round_trips_single_output() {
    let (base, dir) = start().await;
    let client = reqwest::Client::new();
    let (ct, body) = process_body(
        "My Song.m4a",
        b"fake-audio-bytes",
        r#"{"commands":[["-i","My_Song.m4a","-map_metadata","0","-vn","-c:a","flac","-compression_level","12","-y","out.flac"]],"outputs":["out.flac"]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .bearer_auth("secret")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{:?}", resp.status());
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/flac")
    );
    assert_eq!(
        resp.headers()
            .get("x-output-filename")
            .and_then(|v| v.to_str().ok()),
        Some("out.flac")
    );
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"fake-audio-bytes");
    // argv reached ffmpeg verbatim after the prepended -hide_banner.
    let log = argv_log(&dir);
    let args: Vec<&str> = log.lines().collect();
    assert_eq!(args.first(), Some(&"-hide_banner"));
    assert!(args.iter().any(|a| *a == "-compression_level"));
    assert!(args.iter().any(|a| *a == "12"));
}

#[tokio::test]
async fn process_round_trips_upload_larger_than_axum_default_limit() {
    // Regression: axum's 2 MiB DefaultBodyLimit used to truncate the
    // multipart stream mid-part (multer then reported a generic parse
    // error). Real media uploads are tens of MiB.
    let (base, _dir) = start_with_limit(16 * 1024 * 1024).await;
    let client = reqwest::Client::new();
    let big = vec![b'x'; 3 * 1024 * 1024];
    let (ct, body) = process_body(
        "in.bin",
        &big,
        r#"{"commands":[["-i","in.bin","out.bin"]],"outputs":["out.bin"]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .bearer_auth("secret")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let out = resp.bytes().await.unwrap();
    assert_eq!(status, 200, "body: {}", String::from_utf8_lossy(&out[..out.len().min(300)]));
    assert_eq!(out.len(), big.len());
}

#[tokio::test]
async fn process_multi_command_multi_output_zips() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let (ct, body) = process_body(
        "in.bin",
        b"payload",
        r#"{"commands":[["-i","in.bin","step1.bin"],["-i","step1.bin","final.bin"]],"outputs":["step1.bin","final.bin"]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .bearer_auth("secret")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/zip")
    );
    let bytes = resp.bytes().await.unwrap();
    assert!(bytes.starts_with(b"PK\x03\x04"), "zip local header");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("step1.bin"));
    assert!(text.contains("final.bin"));
}

#[tokio::test]
async fn process_undeclared_outputs_collected() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let (ct, body) = process_body(
        "in.bin",
        b"payload",
        r#"{"commands":[["-i","in.bin","made.bin"]]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .bearer_auth("secret")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("x-output-filename")
            .and_then(|v| v.to_str().ok()),
        Some("made.bin")
    );
}

#[tokio::test]
async fn process_validates_request() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let send = |req_json: &'static str| {
        let client = client.clone();
        let base = base.clone();
        async move {
            let (ct, body) = process_body("in.bin", b"data", req_json);
            client
                .post(format!("{base}/v1/process"))
                .bearer_auth("secret")
                .header("content-type", ct)
                .body(body)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    // empty commands
    assert_eq!(send(r#"{"commands":[]}"#).await, 400);
    // empty argv
    assert_eq!(send(r#"{"commands":[[]]}"#).await, 400);
    // NUL in an argument
    assert_eq!(
        send(r#"{"commands":[["-i","a\u0000b","out.bin"]]}"#).await,
        400
    );
    // path-escaping declared output
    assert_eq!(
        send(r#"{"commands":[["-i","in.bin","out.bin"]],"outputs":["../x.bin"]}"#).await,
        400
    );
    // declared output ffmpeg never produces -> 500
    assert_eq!(
        send(r#"{"commands":[["-i","in.bin","out.bin"]],"outputs":["nope.bin"]}"#).await,
        500
    );
    // valid request still works
    assert_eq!(send(r#"{"commands":[["-i","in.bin","out.bin"]]}"#).await, 200);
}

#[tokio::test]
async fn process_rejects_oversized_upload() {
    let (base, _dir) = start_with_limit(8).await;
    let client = reqwest::Client::new();
    let (ct, body) = process_body(
        "in.bin",
        b"this is larger than eight bytes",
        r#"{"commands":[["-i","in.bin","out.bin"]]}"#,
    );
    let resp = client
        .post(format!("{base}/v1/process"))
        .bearer_auth("secret")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 413);
}

#[tokio::test]
async fn probe_returns_ffprobe_json() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/probe"))
        .bearer_auth("secret")
        .header("x-filename", "song.m4a")
        .body(b"fake-media".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["format"]["format_name"], "mp3");
    assert_eq!(body["streams"][0]["codec_name"], "mp3");
}

#[tokio::test]
async fn probe_requires_token_and_nonempty_body() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/probe"))
        .body(b"data".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client
        .post(format!("{base}/probe"))
        .bearer_auth("secret")
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn capabilities_are_parsed_from_binary() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/capabilities")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["ffmpeg"].as_str().unwrap().contains("fake-1.0"));

    let options = body["options"].as_array().unwrap();
    let by_name = |n: &str| {
        options
            .iter()
            .find(|o| o["name"] == n)
            .unwrap_or_else(|| panic!("option {n} present"))
    };
    let c = by_name("c");
    assert_eq!(c["arg"], "codec");
    assert_eq!(c["specifier"], true);
    let f = by_name("f");
    assert_eq!(f["arg"], "fmt");
    let y = by_name("y");
    assert!(y.get("arg").is_none());
    let b = by_name("b");
    assert_eq!(b["arg"], "int");
    assert!(b["default"].as_str().unwrap().contains('0'));
    assert!(b["help"].as_str().unwrap().contains("bit rate"));
    let flags = by_name("flags");
    let consts = flags["constants"].as_array().unwrap();
    assert_eq!(consts[0]["name"], "global_header");
    let filt = by_name("filt");
    assert_eq!(filt["filtering"], true);

    let names = |section: &str| -> Vec<String> {
        body[section]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(names("encoders").contains(&"libx264".to_string()));
    assert!(names("decoders").contains(&"h264".to_string()));
    assert!(names("muxers").contains(&"mp4".to_string()));
    assert!(names("filters").contains(&"scale".to_string()));
    assert!(names("bitstream_filters").contains(&"h264_mp4toannexb".to_string()));
    assert!(names("protocols").contains(&"http".to_string()));
}

#[tokio::test]
async fn legacy_convert_endpoint_is_gone() {
    let (base, _dir) = start().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/convert"))
        .bearer_auth("secret")
        .body(b"data".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}
