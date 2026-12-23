# syntax=docker/dockerfile:1
FROM rust:1.99.1-alpine3.22 AS builder
WORKDIR /src
RUN apk add --no-cache build-base ca-certificates

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations

# x86_64 の旧 CPU でも動く静的バイナリにする。
RUN if [ "$(uname -m)" = x86_64 ]; then \
      export RUSTFLAGS='-C target-cpu=x86-64 -C target-feature=-aes,-avx,-avx2'; \
    fi && \
    cargo build --release --locked --bin portfolio

FROM scratch
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /src/target/release/portfolio /portfolio
USER 65532:65532
EXPOSE 3000
ENTRYPOINT ["/portfolio"]
CMD ["--serve"]
