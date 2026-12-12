# syntax=docker/dockerfile:1
# Toolchain image for the Cloudflare Worker + Durable Object in
# crates/apps/room (worker-rs -> wasm32, then `wrangler deploy`).
#
# The repo is NOT baked in: mount a checkout at /repo at run time.
#   docker run --rm -v "$PWD:/repo" -w /repo room-worker sh
# then inside: cd crates/apps/room && worker-build && npx wrangler@4 deploy

FROM rust:1.100.0-slim-bookworm

# Node.js 22 LTS from the official tarball — debian's nodejs is too old for
# wrangler 4. Version is pinned; bump deliberately. Supports amd64 + arm64.
ARG NODE_VERSION=v22.24.0
# System deps: curl/ca-certificates/xz-utils fetch+extract the node
# tarball; pkg-config + libssl-dev are needed by worker-build's
# openssl-sys dependency (built in the next RUN).
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      curl ca-certificates xz-utils pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/* \
 && case "$(uname -m)" in \
      x86_64)  node_arch=x64 ;; \
      aarch64) node_arch=arm64 ;; \
      *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;; \
    esac \
 && curl -fsSLO "https://nodejs.org/dist/${NODE_VERSION}/node-${NODE_VERSION}-linux-${node_arch}.tar.xz" \
 && tar -xJf "node-${NODE_VERSION}-linux-${node_arch}.tar.xz" -C /usr/local --strip-components=1 \
 && rm "node-${NODE_VERSION}-linux-${node_arch}.tar.xz" \
 && node --version && npm --version

# wasm32 target (also declared in rust-toolchain.toml; installed here so
# the image works even without the mount) + worker-build 0.9.x CLI, which
# drives wasm-bindgen and emits build/worker/shim.mjs for wrangler.
RUN rustup target add wasm32-unknown-unknown \
 && cargo install worker-build --locked

# wrangler is polite in CI; metrics stay off.
ENV WRANGLER_SEND_METRICS=false

WORKDIR /repo
CMD ["sh"]
