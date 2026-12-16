# syntax=docker/dockerfile:1.7
# mintd, the payment processor and the management CLI for the replica lab.
# Build from a clean export of the commit, as up.sh does:
#   git archive HEAD | docker build -f misc/replica-lab/Dockerfile -t cdk-lab/mintd:local -
FROM rust:1.100.1-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_TOOLCHAIN=1.100.1
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release \
      -p cdk-mintd --no-default-features --features postgres,redis,grpc-processor,management-rpc \
      --bin cdk-mintd && \
    cargo build --release -p cdk-payment-processor --no-default-features --features fake --bin cdk-payment-processor && \
    cargo build --release -p cdk-mint-rpc --bin cdk-mint-cli && \
    mkdir -p /out && cp target/release/cdk-mintd target/release/cdk-payment-processor target/release/cdk-mint-cli /out/

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /out/ /usr/local/bin/
CMD ["cdk-mintd"]
