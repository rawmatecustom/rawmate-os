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
# Create and own the runtime state directory before dropping privileges; a
# named volume mounted here must be writable by uid 10001.
RUN mkdir -p /home/rawmate/.rawmate && chown rawmate:rawmate /home/rawmate/.rawmate
USER rawmate
# Keep runtime state inside the mounted /home/rawmate/.rawmate volume; /app is
# not writable by the runtime user. Override via env if needed.
ENV HOME=/home/rawmate \
    RAWMATE_RUNTIME_DB_PATH=/home/rawmate/.rawmate/rawmate.db
ENTRYPOINT ["rawmate"]
CMD ["--help"]
