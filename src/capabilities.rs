//! Runtime introspection of the shipped FFmpeg binary.
//!
//! `GET /capabilities` is generated from the binary itself — `ffmpeg -h full`
//! plus the `-encoders`/`-decoders`/`-muxers`/`-demuxers`/`-filters`/`-bsfs`/
//! `-protocols` listings — so it always matches the FFmpeg build in the
//! container image, with no code generation to maintain. Parsing follows the
//! formats FFmpeg's own help printing produces (`show_help_options` in
//! `fftools/cmdutils.c`: `-%-17s  <help>`, with `[:<stream_spec>]` and
//! `<argname>` folded into the padded head; `av_opt_show2` in
//! `libavutil/opt.c`: `-name <type> E/D/F/V/A/S/X/R/B/T/P-flags <help>
//! (from X to Y) (default Z)`, named constants indented five spaces).

use std::path::Path;
use std::process::Stdio;

use serde::Serialize;
use tokio::process::Command;

/// One named constant of an AVOption (a value for a flags/int option).
#[derive(Debug, Clone, Serialize)]
pub struct ConstInfo {
    pub name: String,
    pub value: String,
}

/// One CLI or AVOption entry parsed from `ffmpeg -h full`.
#[derive(Debug, Clone, Serialize)]
pub struct OptionInfo {
    pub name: String,
    /// Help section the option was listed under, e.g. `Per-stream options`
    /// or `AVCodecContext AVOptions`.
    pub section: String,
    /// Argument placeholder (`<codec>`, `<int>`, …) the option takes, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
    /// Whether the option accepts a stream specifier (`-c:v:0`, `-b:a`, …).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub specifier: bool,
    /// AVOption kind letters (`EDV....P`) for AVOptions; `None` for CLI options.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    /// AVOptions only: the option is set inside a filtergraph, not on the
    /// command line (`   name <type> …` lines have no leading dash).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub filtering: bool,
    pub help: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub constants: Vec<ConstInfo>,
}

/// One codec/format/filter/protocol entry from a `ffmpeg -<kind>` listing.
#[derive(Debug, Clone, Serialize)]
pub struct EntryInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    pub description: String,
}

/// The full capability dump served at `GET /capabilities`.
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    /// First line of `ffmpeg -version`.
    pub ffmpeg: String,
    pub options: Vec<OptionInfo>,
    pub encoders: Vec<EntryInfo>,
    pub decoders: Vec<EntryInfo>,
    pub muxers: Vec<EntryInfo>,
    pub demuxers: Vec<EntryInfo>,
    pub filters: Vec<EntryInfo>,
    pub bitstream_filters: Vec<EntryInfo>,
    pub protocols: Vec<EntryInfo>,
}

const AVOPT_TYPES: &[&str] = &[
    "<flags>", "<int>", "<int64>", "<unsigned>", "<uint64>", "<double>", "<float>", "<string>",
    "<rational>", "<binary>", "<dictionary>", "<image_size>", "<video_rate>", "<pix_fmt>",
    "<sample_fmt>", "<duration>", "<color>", "<channel_layout>", "<boolean>",
];

fn is_avopt_type(token: &str) -> bool {
    AVOPT_TYPES.contains(&token)
        || (token.starts_with("[<") && token.ends_with(">]") && token.len() <= 18)
}

fn is_flag_letters(token: &str) -> bool {
    token.len() == 11
        && token
            .chars()
            .all(|c| matches!(c, 'E' | 'D' | 'F' | 'V' | 'A' | 'S' | 'X' | 'R' | 'B' | 'T' | 'P' | '.'))
}

/// Splits trailing ` (from X to Y)` / ` (default Z)` annotations off help text.
fn split_annotations(help: &str) -> (String, Option<String>, Option<String>) {
    let mut text = help.trim_end().to_string();
    let mut default = None;
    let mut range = None;
    if let Some(pos) = text.rfind(" (default ") {
        if text.ends_with(')') {
            default = Some(text[pos + " (default ".len()..text.len() - 1].to_string());
            text.truncate(pos);
        }
    }
    if let Some(pos) = text.rfind(" (from ") {
        if text.ends_with(')') {
            range = Some(text[pos + " (from ".len()..text.len() - 1].to_string());
            text.truncate(pos);
        }
    }
    (text.trim_end().to_string(), range, default)
}

/// Parses `ffmpeg -h full` output into option entries.
/// Constants attach to the preceding option they were listed under.
pub fn parse_help_full(text: &str) -> Vec<OptionInfo> {
    let mut options: Vec<OptionInfo> = Vec::new();
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        // Section headers sit at column 0 and end with ':' (e.g.
        // `Per-stream options:`, `Print help / information / capabilities:`,
        // `AVCodecContext AVOptions:`).
        if !trimmed.starts_with('-') && trimmed.ends_with(':') && indent == 0 {
            section = trimmed.trim_end_matches(':').to_string();
            continue;
        }
        let mut tokens = trimmed.split_whitespace().peekable();
        let first = match tokens.next() {
            Some(t) => t,
            None => continue,
        };
        // Named constants: five-space indent, `name value …`.
        if indent >= 5 && !trimmed.starts_with('-') {
            let value = tokens.next().unwrap_or_default();
            if value.parse::<i64>().is_ok() || value.parse::<u64>().is_ok() {
                let name = first.trim_start_matches('+').to_string();
                if let Some(last) = options.last_mut() {
                    // Only attach when plausibly a group member (CLI option
                    // sections never print constants).
                    if last.section.contains("AVOptions") {
                        last.constants.push(ConstInfo { name, value: value.to_string() });
                        continue;
                    }
                }
            }
            continue;
        }
        // The 9.x "Getting help:" preamble indents its `-h -- …` lines by
        // four spaces; those are prose, not options.
        if indent >= 4 && trimmed.starts_with('-') {
            continue;
        }
        if let Some(head) = first.strip_prefix('-') {
            if head.is_empty() {
                continue;
            }
            let specifier = head.contains("[:");
            let name = head.split('[').next().unwrap_or(head).to_string();
            let mut arg = None;
            let mut flags = None;
            // Optional `<arg>` / `<type>` token, then optional AVOption flags.
            if let Some(next) = tokens.peek() {
                if next.starts_with('<') && next.ends_with('>') {
                    arg = Some(tokens.next().unwrap().trim_matches(['<', '>']).to_string());
                }
            }
            if section.contains("AVOptions") {
                if let Some(next) = tokens.peek() {
                    if is_flag_letters(next) {
                        flags = Some(tokens.next().unwrap().to_string());
                    }
                }
            } else if arg.as_deref() == Some(name.as_str()) {
                // FFmpeg 9.x prints some boolean CLI switches with a
                // self-named placeholder (`-hide_banner <hide_banner>`).
                // That is not a real argument.
                arg = None;
            }
            let help_raw: Vec<&str> = tokens.collect();
            let (help, range, default) = split_annotations(&help_raw.join(" "));
            options.push(OptionInfo {
                name,
                section: section.clone(),
                arg,
                specifier,
                flags,
                filtering: false,
                help,
                range,
                default,
                constants: Vec::new(),
            });
            continue;
        }
        // Filtering AVOptions have no dash: `   name <type> <flags> <help>`.
        let second = tokens.peek().copied().unwrap_or_default();
        if is_avopt_type(second) {
            let name = first.to_string();
            let arg = Some(tokens.next().unwrap().trim_matches(['<', '>', '[', ']']).to_string());
            let mut flags = None;
            if let Some(next) = tokens.peek() {
                if is_flag_letters(next) {
                    flags = Some(tokens.next().unwrap().to_string());
                }
            }
            let help_raw: Vec<&str> = tokens.collect();
            let (help, range, default) = split_annotations(&help_raw.join(" "));
            options.push(OptionInfo {
                name,
                section: section.clone(),
                arg,
                specifier: false,
                flags,
                filtering: true,
                help,
                range,
                default,
                constants: Vec::new(),
            });
        }
    }
    options
}

/// Parses one `ffmpeg -encoders`-style listing. Entries sit below a `------`
/// separator; the optional leading token is a flags field when it consists
/// solely of flag letters/dots/brackets.
pub fn parse_listing(text: &str) -> Vec<EntryInfo> {
    let mut entries = Vec::new();
    // Older FFmpeg separates the legend from entries with a `------` rule;
    // 9.x `-bsfs`/`-protocols` listings have no rule (protocols are grouped
    // under `Input:`/`Output:` headers instead). Handle both.
    let has_separator = text.lines().any(|l| l.trim_start().starts_with("---"));
    let mut seen_separator = !has_separator;
    for line in text.lines() {
        if line.trim_start().starts_with("---") {
            seen_separator = true;
            continue;
        }
        if !seen_separator {
            continue;
        }
        // Group headers (and the title line) in separator-less listings.
        if line.trim().ends_with(':') {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        let first = match tokens.next() {
            Some(t) => t,
            None => continue,
        };
        let is_flags = first.len() <= 8
            && first
                .chars()
                .all(|c| c.is_ascii_uppercase() || matches!(c, '.' | '[' | ']'));
        if is_flags {
            if let Some(name) = tokens.next() {
                let description: Vec<&str> = tokens.collect();
                entries.push(EntryInfo {
                    name: name.to_string(),
                    flags: Some(first.to_string()),
                    description: description.join(" "),
                });
                continue;
            }
        }
        let description: Vec<&str> = tokens.collect();
        entries.push(EntryInfo {
            name: first.to_string(),
            flags: None,
            description: description.join(" "),
        });
    }
    entries
}

async fn run_capture(program: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    // ffmpeg prints help/listings to stdout; fall back to stderr just in case.
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !stdout.trim().is_empty() {
        Some(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if stderr.trim().is_empty() {
            None
        } else {
            Some(stderr)
        }
    }
}

/// Builds the capability dump by running the configured binaries.
pub async fn build_capabilities(ffmpeg_bin: &Path) -> Capabilities {
    let version = run_capture(ffmpeg_bin, &["-version"])
        .await
        .and_then(|out| out.lines().next().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    let help = run_capture(ffmpeg_bin, &["-h", "full"])
        .await
        .unwrap_or_default();
    let listing = |flag: &'static str| async move {
        run_capture(ffmpeg_bin, &[flag])
            .await
            .map(|out| parse_listing(&out))
            .unwrap_or_default()
    };
    let (encoders, decoders, muxers, demuxers, filters, bsfs, protocols) = tokio::join!(
        listing("-encoders"),
        listing("-decoders"),
        listing("-muxers"),
        listing("-demuxers"),
        listing("-filters"),
        listing("-bsfs"),
        listing("-protocols"),
    );
    Capabilities {
        ffmpeg: version,
        options: parse_help_full(&help),
        encoders,
        decoders,
        muxers,
        demuxers,
        filters,
        bitstream_filters: bsfs,
        protocols,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Trimmed sample in FFmpeg's exact print formats. CLI lines:
    // `-%-17s  <help>` with `[:<stream_spec>] <arg>` in the head field;
    // AVOptions: `-name <type> <11 flag chars> help (from ..) (default ..)`,
    // filtering options without a dash, constants indented five spaces.
    const SAMPLE: &str = "\
ffmpeg version 7.1 Copyright (c) 2000-2024 the FFmpeg developers
Usage: ffmpeg [options] [[infile options] -i infile]... {[outfile options] outfile}...

Print help / information / capabilities:
-licence             show license
-version              Show version

Advanced global options:
-hide_banner <hide_banner>  do not show program banner

Per-file options (input and output):
-f <fmt>             force container format (auto-detected otherwise)
-y                   overwrite output files

Per-stream options:
-c[:<stream_spec>] <codec>  select encoder/decoder ('copy' to copy stream without reencoding)
-b[:<stream_spec>] <bitrate> set bitrate (in bits/s)
";

    #[test]
    fn parses_cli_options_with_args_and_specifiers() {
        let options = parse_help_full(SAMPLE);
        let by_name = |n: &str| options.iter().find(|o| o.name == n).expect(n);

        let f = by_name("f");
        assert_eq!(f.arg.as_deref(), Some("fmt"));
        assert!(!f.specifier);
        assert_eq!(f.section, "Per-file options (input and output)");

        let y = by_name("y");
        assert_eq!(y.arg, None);
        assert_eq!(y.help, "overwrite output files");

        // FFmpeg 9.x boolean self-placeholder is not a real argument.
        let hb = by_name("hide_banner");
        assert_eq!(hb.arg, None);
        assert_eq!(hb.help, "do not show program banner");

        let c = by_name("c");
        assert!(c.specifier);
        assert_eq!(c.arg.as_deref(), Some("codec"));
        assert_eq!(c.section, "Per-stream options");
    }

    #[test]
    fn parses_avoptions_types_flags_ranges_defaults_and_constants() {
        let text = "\
AVCodecContext AVOptions:
  -b <int>           ED.A....... set bit rate (from 0 to INT_MAX) (default 0)
  -flags <flags>     ED.A....... generic encoder flags (default 0)
     +global_header  4194304 .....
     +bitexact       1 .....
   avc_types <flags>  F...A...... select AVC types (default 0)
";
        let options = parse_help_full(text);
        assert_eq!(options.len(), 3);

        let b = &options[0];
        assert_eq!(b.name, "b");
        assert_eq!(b.arg.as_deref(), Some("int"));
        assert_eq!(b.flags.as_deref(), Some("ED.A......."));
        assert_eq!(b.help, "set bit rate");
        assert_eq!(b.range.as_deref(), Some("0 to INT_MAX"));
        assert_eq!(b.default.as_deref(), Some("0"));

        let flags = &options[1];
        assert_eq!(flags.constants.len(), 2);
        assert_eq!(flags.constants[0].name, "global_header");
        assert_eq!(flags.constants[0].value, "4194304");

        let filt = &options[2];
        assert!(filt.filtering);
        assert_eq!(filt.name, "avc_types");
        assert_eq!(filt.arg.as_deref(), Some("flags"));
    }

    #[test]
    fn parses_listings() {
        let text = "\
Encoders:
 V..... = Video
 A..... = Audio
 ------
 V..... libx264              libx264 H.264 (codec h264)
 A..... libmp3lame           MP3 (codec mp3)
";
        let entries = parse_listing(text);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "libx264");
        assert_eq!(entries[0].flags.as_deref(), Some("V....."));
        assert!(entries[0].description.contains("H.264"));
        assert_eq!(entries[1].name, "libmp3lame");
    }

    #[test]
    fn parses_separatorless_listings() {
        // FFmpeg 9.x -bsfs: bare names, no legend/rule.
        let bsfs = parse_listing("Bitstream filters:\naac_adtstoasc\nchomp\n");
        assert_eq!(bsfs.len(), 2);
        assert_eq!(bsfs[0].name, "aac_adtstoasc");
        // FFmpeg 9.x -protocols: Input:/Output: groups.
        let protos = parse_listing("Supported file protocols:\nInput:\n  async\n  file\nOutput:\n  http\n");
        assert_eq!(protos.len(), 3);
        assert_eq!(protos[2].name, "http");
    }

    #[test]
    fn parses_listing_without_flags() {
        let text = "Supported file protocols:\n------\nasync\nfile\nhttp  Hypertext Transfer Protocol\n";
        let entries = parse_listing(text);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].name, "http");
        assert!(entries[2].description.contains("Hypertext"));
        assert_eq!(entries[0].flags, None);
    }
}
