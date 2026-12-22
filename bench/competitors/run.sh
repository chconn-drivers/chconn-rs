#!/usr/bin/env bash
# Builds the harness, starts a pinned ClickHouse container, runs every client × workload
# (1 warm-up + 5 timed runs each, every run its own process) and removes the container.
# Extra arguments go to the runner, e.g. `./run.sh --workload=select --runs=3`.
set -euo pipefail
cd "$(dirname "$0")"

NAME=chconnrs-bench
TCP_PORT=${CHCONN_BENCH_TCP_PORT:-29400}
HTTP_PORT=${CHCONN_BENCH_HTTP_PORT:-29423}
SERVER_CPUS=${CHCONN_BENCH_SERVER_CPUS:-4-11}

cargo build --release --bins

docker rm -f "$NAME" >/dev/null 2>&1 || true
docker run -d --name "$NAME" --cpus=4 --memory=4g --cpuset-cpus="$SERVER_CPUS" \
  -p "127.0.0.1:$TCP_PORT:9000" -p "127.0.0.1:$HTTP_PORT:8123" \
  --ulimit nofile=262144:262144 -e CLICKHOUSE_SKIP_USER_SETUP=1 \
  clickhouse/clickhouse-server:26.8 >/dev/null
trap 'docker rm -f "$NAME" >/dev/null' EXIT

for _ in $(seq 120); do
  curl -sf "http://127.0.0.1:$HTTP_PORT/ping" >/dev/null && break
  sleep 0.5
done

export CHCONN_BENCH_URL="127.0.0.1:$TCP_PORT"
export CHCONN_BENCH_HTTP_URL="http://127.0.0.1:$HTTP_PORT"
./target/release/runner "$@"
