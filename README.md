# ffmpeg-http

A thin, generic HTTP wrapper around FFmpeg/FFprobe packaged as a container
image derived from
[`ghcr.io/linuxserver/ffmpeg`](https://hub.docker.com/r/linuxserver/ffmpeg)
(pinned by digest in the `Dockerfile`): upload media files with FFmpeg argv
commands, get the processed files back.

Any FFmpeg command — video, audio, images, subtitles, filters — works, plus a
ffprobe endpoint and a runtime-generated capability dump. Clients send
explicit argv to `POST /v1/process` (see below).

## API

All job endpoints require the shared token:

```
Authorization: Bearer <CONVERTER_TOKEN>
# or: X-API-Key: <CONVERTER_TOKEN>
```

A token holder can run arbitrary FFmpeg argv inside the container — the
token is the trust boundary (bind the port to loopback or a tailnet IP, as
in the examples below).

### `GET /health`

```json
{"status": "ok", "version": "1.0.0", "ffmpeg": "ffmpeg version 9.1 …", "ffprobe": "ffprobe version 9.1 …", "free_slots": 2}
```

### `POST /v1/process`

`multipart/form-data` with two kinds of parts:

- **File parts** (any field name): the input files. Filenames are sanitized
  and stored under those names in a per-job directory; refer to them by the
  sanitized name in commands (e.g. upload `My Song.m4a`, reference
  `My_Song.m4a`).
- **`request`** part (`Content-Type: application/json`):

  ```json
  {
    "commands": [["-i", "input.mp4", "-vf", "scale=1280:-2", "-c:v", "libx264", "-c:a", "copy", "output.mp4"]],
    "outputs": ["output.mp4"]
  }
  ```

  `commands` is a non-empty list of FFmpeg argv lists (without the `ffmpeg`
  program name; `-hide_banner` is prepended automatically), run sequentially
  in the job directory. `outputs` optionally declares which files to return;
  when omitted, every non-input file produced is returned.

Responses:

- **One output file** → raw bytes, `Content-Type` guessed from the extension,
  `X-Output-Filename` header set.
- **Several output files** → `application/zip` containing all of them,
  `X-Output-Filename: outputs.zip`.
- Declared-but-missing or empty outputs, and any FFmpeg failure, are errors
  (stderr tail included).

Jobs are synchronous: the request runs until encoding finishes. Concurrency
is bounded by `MAX_CONCURRENT`; excess requests get an immediate `429`
rather than queueing.

```bash
curl -X POST http://localhost:8080/v1/process \
  -H "Authorization: Bearer $CONVERTER_TOKEN" \
  -F 'request={"commands":[["-i","song.m4a","-map_metadata","0","-vn","-c:a","flac","-compression_level","12","-y","song.flac"]],"outputs":["song.flac"]};type=application/json' \
  -F 'file=@song.m4a' -o song.flac
```

### `POST /probe`

Raw file body (send the original name in `X-Filename`). Runs
`ffprobe -show_format -show_streams -show_chapters -of json` and returns the
JSON verbatim.

```bash
curl -X POST http://localhost:8080/probe \
  -H "Authorization: Bearer $CONVERTER_TOKEN" \
  -H "X-Filename: song.m4a" --data-binary @song.m4a
```

### `GET /capabilities`

A machine-readable dump of what the shipped binaries support, generated at
runtime by parsing `ffmpeg -h full` and the `ffmpeg -encoders` / `-decoders`
/ `-muxers` / `-demuxers` / `-filters` / `-bsfs` / `-protocols` listings:

```json
{
  "ffmpeg": "ffmpeg version 9.1 …",
  "options": [
    {"name": "c", "section": "Per-stream options", "arg": "codec", "specifier": true, "help": "select encoder/decoder …"},
    {"name": "b", "section": "AVCodecContext AVOptions", "arg": "int", "flags": "EDV........", "help": "set bit rate", "range": "0 to INT_MAX", "default": "0"}
  ],
  "encoders": [{"name": "libx264", "flags": "V.....", "description": "libx264 H.264 (codec h264)"}],
  "decoders": [], "muxers": [], "demuxers": [], "filters": [], "bitstream_filters": [], "protocols": []
}
```

Option fields: `arg` is the placeholder the option takes (`<codec>`,
`<int>`, …; absent for boolean switches), `specifier` marks stream-specifier
options (`-c:v:0`), AVOptions carry the `EDFVASXR BTP` flag letters, a
`range`/`default` when printed, named `constants` for flags/int options, and
`filtering` for options set inside filtergraphs rather than on the CLI.

Errors are JSON `{"error": "…"}`: `400` invalid request (bad JSON, argv
constraints, unreadable upload), `401` bad token, `413` upload too large,
`422` ffprobe rejected the input, `429` all job slots busy (with
`Retry-After`), `504` job timed out, `500` FFmpeg failed or produced no
declared output (stderr tail included).

## Configuration (environment)

| Variable | Default | Meaning |
|---|---|---|
| `CONVERTER_TOKEN` | *(required)* | Shared secret. Server refuses to start when unset unless `CONVERTER_ALLOW_INSECURE=1`. |
| `BIND` | `0.0.0.0:8080` | Listen address. |
| `MAX_UPLOAD_BYTES` | `536870912` (512 MiB) | Total upload size limit per request. |
| `MAX_CONCURRENT` | `2` | Simultaneous jobs. |
| `JOB_TIMEOUT_SECS` | `1800` | Per-job timeout (all commands together); FFmpeg is killed after this. |
| `TEMP_DIR` | `/tmp/ffmpeg-http` | Work directory root. |
| `FFMPEG_BIN` | `ffmpeg` | FFmpeg binary path. |
| `FFPROBE_BIN` | `ffprobe` | FFprobe binary path. |

## Running

With Docker:

```bash
docker build -t ffmpeg-http:local .
docker run -d --name ffmpeg-http \
  -p 127.0.0.1:8080:8080 \
  -e CONVERTER_TOKEN=change-me \
  ffmpeg-http:local
```

With Apple `container` on macOS (bind to a Tailscale IP to expose it on your
tailnet only):

```bash
./build-container.sh   # wraps the build for this machine's container setup
container run -d --name ffmpeg-http \
  -p 100.x.y.z:8080:8080 \
  -e CONVERTER_TOKEN=change-me \
  ffmpeg-http:local
```

Published images (GHCR, built by GitHub Actions on tags) can be pulled
instead of building locally.

> **Apple `container` build note:** the builder VM's stub resolver
> (`192.168.64.1`) refuses DNS queries (observed with `container` 1.8), so
> cargo cannot reach `index.crates.io` during the build. `./build-container.sh`
> passes `--dns 1.1.1.1` to `container build` to work around it (override
> with e.g. `DNS=8.8.8.8`); with Docker the plain build needs no workaround.
> Building offline with vendored dependencies also works as a fallback.

## Development

```bash
cargo test            # unit + HTTP integration tests (fake ffmpeg/ffprobe scripts)
cargo run             # needs CONVERTER_TOKEN and real ffmpeg/ffprobe on PATH
```

## Licence

MIT
