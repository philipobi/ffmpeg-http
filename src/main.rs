//! `ffmpeg-http` binary: reads configuration from the environment and serves
//! the conversion API. See the crate documentation for details.

use ffmpeg_http::{run, Config};

#[tokio::main]
async fn main() {
    let cfg = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("ffmpeg-http: {err}");
            std::process::exit(2);
        }
    };
    if let Err(err) = run(cfg).await {
        eprintln!("ffmpeg-http: {err}");
        std::process::exit(1);
    }
}
