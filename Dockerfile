# syntax=docker/dockerfile:1
FROM node:22-bookworm-slim AS ui-builder

WORKDIR /ui
COPY ui/package.json ui/package-lock.json* ./
RUN npm ci || npm install
COPY ui/ ./
RUN npm run build

FROM rust:1.98-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY submodules/FerroHost/Cargo.toml submodules/FerroHost/Cargo.lock ./submodules/FerroHost/
COPY submodules/FerroHost/adapters ./submodules/FerroHost/adapters
COPY submodules/FerroHost/build ./submodules/FerroHost/build
COPY submodules/FerroHost/contracts ./submodules/FerroHost/contracts
COPY submodules/FerroHost/host ./submodules/FerroHost/host
COPY submodules/FerroHost/proto ./submodules/FerroHost/proto
COPY submodules/FerroHost/registry ./submodules/FerroHost/registry

RUN cargo build --locked --release --package fl-cli --bin fl

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git util-linux \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/fl /usr/local/bin/fl
COPY --from=ui-builder /ui/dist /usr/share/ferroloop/ui
RUN ln -s /usr/local/bin/fl /usr/local/bin/agent-msg \
    && ln -s /usr/local/bin/fl /usr/local/bin/agent-bus-mcp \
    && ln -s /usr/local/bin/fl /usr/local/bin/agent-bus-claude-hook

WORKDIR /workspace
EXPOSE 8420

ENTRYPOINT ["/usr/local/bin/fl"]
CMD ["hub", "serve", "--listen", "0.0.0.0:8420", "--ui-dir", "/usr/share/ferroloop/ui"]
