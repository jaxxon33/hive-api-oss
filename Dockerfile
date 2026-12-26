# hive-api container image. Build: docker build --build-arg HIVE_API_COMMIT=$(git rev-parse HEAD) -t hive-api .
FROM rust:1.98-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS build
WORKDIR /src
COPY . .
ARG HIVE_API_COMMIT=""
ENV HIVE_API_COMMIT=${HIVE_API_COMMIT}
RUN cargo build --release --locked --bin hive-api

FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /state hive \
    && install -d -o hive -g hive -m 0700 /state
COPY --from=build /src/target/release/hive-api /usr/local/bin/hive-api
USER hive
ENV HIVE_STATE_DIR=/state HIVE_BIND_HOST=0.0.0.0 HIVE_PORT=3192
EXPOSE 3192
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD ["bash", "-ec", "exec 3<>/dev/tcp/127.0.0.1/$HIVE_PORT; printf 'GET /api/version HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n' >&3; head -n1 <&3 | grep -q ' 200 '"]
ENTRYPOINT ["/usr/local/bin/hive-api"]
