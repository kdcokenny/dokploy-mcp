# ----- Native Build Stage -----
FROM rust:1-bookworm AS native-builder
WORKDIR /app
ARG TARGETARCH

COPY package.json ./
COPY native/Cargo.toml native/Cargo.lock ./native/
COPY native/build.rs ./native/build.rs
COPY native/src ./native/src
COPY native/generated ./native/generated

RUN apt-get update \
    && apt-get install -y --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/*
RUN case "$TARGETARCH" in \
      amd64) RUST_TARGET=x86_64-unknown-linux-musl ;; \
      arm64) RUST_TARGET=aarch64-unknown-linux-musl ;; \
      *) echo "Unsupported Docker architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && rustup target add "$RUST_TARGET" \
    && cargo build --locked --release --manifest-path native/Cargo.toml --target "$RUST_TARGET" \
    && cp "native/target/$RUST_TARGET/release/dokploy-mcp-native" /tmp/dokploy-mcp-native

# ----- Node Build Stage -----
FROM node:lts-bookworm-slim AS builder
WORKDIR /app

# Install pnpm
RUN corepack enable && corepack prepare pnpm@10.34.5 --activate

# Copy package and configuration
COPY package.json pnpm-lock.yaml tsconfig.json ./

# Copy source code
COPY src ./src

# Install dependencies and build the HTTP/SSE compatibility server
RUN pnpm install --frozen-lockfile && pnpm run build:node

# Add the native stdio server under the name selected by src/index.ts
ARG TARGETARCH
COPY --from=native-builder /tmp/dokploy-mcp-native /tmp/dokploy-mcp-native
RUN case "$TARGETARCH" in \
      amd64) NODE_ARCH=x64 ;; \
      arm64) NODE_ARCH=arm64 ;; \
      *) echo "Unsupported Docker architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && mkdir -p build/native \
    && cp /tmp/dokploy-mcp-native "build/native/dokploy-mcp-linux-$NODE_ARCH" \
    && chmod 755 "build/native/dokploy-mcp-linux-$NODE_ARCH"

# ----- Production Stage -----
FROM node:lts-bookworm-slim
WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Install pnpm
RUN corepack enable && corepack prepare pnpm@10.34.5 --activate

# Copy built artifacts
COPY --from=builder /app/build ./build

# Copy package.json and lockfile for production install
COPY package.json pnpm-lock.yaml ./

# Install only production dependencies
RUN pnpm install --prod --frozen-lockfile --ignore-scripts

# Expose port 3000 (internal container port)
EXPOSE 3000

# Add health check for HTTP mode
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
  CMD node -e "const m=(process.env.MCP_TRANSPORT||'').toLowerCase();if(!['http','sse'].includes(m))process.exit(0);fetch('http://127.0.0.1:3000/health').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"

# Default command supports both stdio and HTTP modes
CMD ["node", "build/index.js"]
