# syntax=docker/dockerfile:1
# Builder: rust 1.85 satisfies workspace rust-version = "1.80".
FROM rust:1.85-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# -p rawmate-cli builds only the CLI + its dep graph; workspace skeletons
# (rawmate-workflow, rawmate-matching) are not compiled.
RUN cargo build --release -p rawmate-cli --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 rawmate
COPY --from=builder /app/target/release/rawmate /usr/local/bin/rawmate
WORKDIR /app
COPY --chown=rawmate:rawmate agents ./agents
COPY --chown=rawmate:rawmate rawmate.toml.example ./rawmate.toml.example
USER rawmate
# Point the runtime DB at the home dir so it lands in the mounted volume,
# not the (read-only-in-spirit) /app workdir. Override via env if needed.
ENV HOME=/home/rawmate \
    RAWMATE_RUNTIME_DB_PATH=/home/rawmate/rawmate.db
ENTRYPOINT ["rawmate"]
CMD ["--help"]
