# syntax=docker/dockerfile:1

FROM alpine:3 AS builder
RUN apk add --no-cache rust cargo gcc musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY packaging ./packaging
COPY src ./src
RUN RUSTFLAGS="-D warnings -C target-feature=+crt-static" cargo build --release --locked

FROM alpine:3
RUN apk add --no-cache bash ca-certificates curl libstdc++ libgcc \
    && adduser -D -h /home/firstping -s /bin/sh firstping \
    && mkdir -p \
        /home/firstping/.local/bin \
        /home/firstping/.gemini \
        /home/firstping/.config/antigravity-firstping \
        /home/firstping/.local/state/antigravity-firstping \
    && chown -R firstping:firstping /home/firstping

COPY --from=builder /src/target/release/antigravity-firstping /usr/local/bin/antigravity-firstping

USER firstping
WORKDIR /home/firstping
ENV HOME=/home/firstping
ENV PATH="/home/firstping/.local/bin:/usr/local/bin:/usr/bin:/bin"

# Install official Antigravity CLI (`agy`) at build time (auto-detects linux_amd64_musl / linux_arm64_musl).
RUN curl -fsSL https://antigravity.google/cli/install.sh | bash \
    && rm -rf /home/firstping/.cache \
    && agy --version \
    && antigravity-firstping --version

ENTRYPOINT ["antigravity-firstping"]
CMD ["run"]
