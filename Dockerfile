# Build the Rust server, then layer it onto the prebuilt FFmpeg image so the
# FFmpeg version is identical everywhere this image runs.
FROM --platform=$BUILDPLATFORM rust:1-alpine AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN apk add --no-cache musl-dev \
    && TARGET=$(case "$TARGETARCH" in amd64) echo x86_64;; arm64) echo aarch64;; *) echo "$TARGETARCH";; esac)-unknown-linux-musl \
    && rustup target add "$TARGET" \
    && cargo build --release --target "$TARGET" \
    && cp "target/$TARGET/release/ffmpeg-http" /ffmpeg-http

# Pinned by digest (linuxserver ffmpeg 9.1, build 9.1-cli-ls95 at pin time):
# bump deliberately so the shipped FFmpeg version only changes on purpose.
FROM ghcr.io/linuxserver/ffmpeg@sha256:b29672f46e7000720b90989f317688b01e815c395ebc1c1e82ebcecc95defa61
COPY --from=build /ffmpeg-http /usr/local/bin/ffmpeg-http
EXPOSE 8080
# Bypass the LinuxServer wrapper entrypoint; this server spawns ffmpeg
# directly and runs as the container's root user inside its own VM.
ENTRYPOINT ["/usr/local/bin/ffmpeg-http"]
