# 全量 Rust 迁移后的唯一 Dockerfile（Rust 构建阶段 + Debian slim 运行阶段）。
# 构建：docker build -t nanoquant:latest .
# 运行阶段不包含解释器运行时、包管理器与解释器健康检查。
#
# 依赖层使用 cargo-chef：先根据 manifests 生成 recipe 并编译依赖，
# 再复制真实源码，仅源码变化时复用依赖层。本机无 Docker，需由 CI
# docker-image-assert 验证镜像构建。

# ---- 前端构建 ----
FROM node:20.18-alpine AS frontend
WORKDIR /build
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY frontend/ ./
RUN npm run build

# ---- Rust 依赖层 ----
# 依赖最大 MSRV 为 1.88（icu_* 2.4.0 等使用 edition 2024），1.83 无法编译本锁文件。
FROM lukemathwalker/cargo-chef:latest-rust-1.90 AS chef
WORKDIR /build
# rusqlite/libsqlite3-sys (bundled) and ring need a C toolchain; the rust image does not ship one.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev make perl \
    && rm -rf /var/lib/apt/lists/*

FROM chef AS planner
COPY rust/ ./rust/
RUN cd rust/nanoquant \
    && cargo chef prepare --recipe-path /build/recipe-nanoquant.json \
    && cd ../exec-core \
    && cargo chef prepare --recipe-path /build/recipe-exec-core.json

FROM chef AS builder
COPY --from=planner /build/recipe-nanoquant.json /build/recipe-exec-core.json ./
COPY rust/nanoquant-model-sdk /nanoquant-model-sdk
COPY rust/models /models
RUN cargo chef cook --release --recipe-path recipe-nanoquant.json
RUN mkdir -p exec-core \
    && cd exec-core \
    && cargo chef cook --release --recipe-path /build/recipe-exec-core.json

COPY rust/nanoquant/Cargo.toml rust/nanoquant/Cargo.lock ./
COPY rust/nanoquant/build.rs ./build.rs
COPY rust/nanoquant/src ./src
COPY rust/exec-core/Cargo.toml rust/exec-core/Cargo.lock ./exec-core/
COPY rust/exec-core/src ./exec-core/src
RUN cargo build --release --locked \
    && cargo build --release --locked --manifest-path exec-core/Cargo.toml \
    && cargo build --release --locked --manifest-path /models/nq-qxqy/1.0.0/Cargo.toml

# ---- 运行时 ----
FROM debian:bookworm-slim
ENV NANOQUANT_HOME=/app \
    NANOQUANT_PORT=8899 \
    NANOQUANT_DB=/app/data/nanoquant.db \
    NANOQUANT_FRONTEND=/app/frontend/dist
WORKDIR /app

RUN useradd --create-home --uid 1000 nanoquant

COPY --from=builder /build/target/release/nanoquant /usr/local/bin/nanoquant
COPY --from=builder /build/exec-core/target/release/exec-core /usr/local/bin/exec-core
COPY --from=builder /models/nq-qxqy/1.0.0/target/release/nq-signal-model /app/seed-models/nq-qxqy/1.0.0/nq-signal-model
COPY rust/models/nq-qxqy/1.0.0/manifest.json /app/seed-models/nq-qxqy/1.0.0/manifest.json
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
COPY --from=frontend /build/dist /app/frontend/dist

RUN chmod +x /usr/local/bin/docker-entrypoint.sh \
    && mkdir -p /app/data /app/logs \
    && chown -R nanoquant:nanoquant /app
USER nanoquant

EXPOSE 8899
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD ["/usr/local/bin/nanoquant", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["nanoquant"]