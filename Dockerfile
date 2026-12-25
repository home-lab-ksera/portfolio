# syntax=docker/dockerfile:1
FROM rust:1.99.1-alpine3.22 AS builder
WORKDIR /src
RUN apk add --no-cache build-base ca-certificates

COPY Cargo.toml Cargo.lock ./
# 依存だけを先にビルドし、レイヤーのキャッシュを効かせる。src や migrations を変えても依存は再ビルドしない。
# RUSTFLAGS は依存のフィンガープリントに含まれるので、本ビルドと同じ条件にする。
RUN set -eux; \
    mkdir -p src; \
    : > src/lib.rs; \
    echo 'fn main() {}' > src/main.rs; \
    if [ "$(uname -m)" = x86_64 ]; then \
      export RUSTFLAGS='-C target-cpu=x86-64 -C target-feature=-aes,-avx,-avx2'; \
    fi; \
    cargo build --release --locked --bin portfolio; \
    rm -rf src

COPY src ./src
COPY migrations ./migrations

# COPY は元の mtime を保つので、依存のビルドより古いと cargo が再ビルドしない。触ってからビルドする。
RUN find src migrations -type f -exec touch {} +

# x86_64 の旧 CPU でも動く静的バイナリにする。
RUN if [ "$(uname -m)" = x86_64 ]; then \
      export RUSTFLAGS='-C target-cpu=x86-64 -C target-feature=-aes,-avx,-avx2'; \
    fi && \
    cargo build --release --locked --bin portfolio

FROM scratch
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /src/target/release/portfolio /portfolio
# migration は実行時に読む（sqlx の macros feature を使わない）。
COPY migrations /migrations
USER 65532:65532
EXPOSE 3000
ENTRYPOINT ["/portfolio"]
CMD ["--serve"]
