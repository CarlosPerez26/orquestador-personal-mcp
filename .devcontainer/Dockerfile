# Dev Container Dockerfile (Entorno aislado para Rust + SQLite)
FROM rust:1-slim-bookworm

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    curl \
    git \
    build-essential \
    pkg-config \
    libsqlite3-dev \
    sqlite3 \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy

WORKDIR /workspace

CMD ["/bin/bash"]
