#!/usr/bin/env bash
# イメージが起動して /health に応えることを確かめる。DB には接続しない（接続は遅延する）。
set -euo pipefail

image=${1:-portfolio:ci}
container_id=$(docker run --rm -d -p 127.0.0.1::3000 \
  -e DATABASE_URL=postgres://smoke:smoke@127.0.0.1:1/smoke "$image")
trap 'docker rm -f "$container_id" >/dev/null 2>&1 || true' EXIT
base_url="http://$(docker port "$container_id" 3000/tcp)"
for attempt in {1..50}; do
  if curl -fsS "$base_url/health" >/dev/null 2>&1; then break; fi
  if ((attempt == 50)); then docker logs "$container_id" >&2; printf 'portfolio did not become ready\n' >&2; exit 1; fi
  sleep 0.1
done
test "$(curl -fsS "$base_url/health")" = ok
# 状態を変える要求は、専用ヘッダーがなければ DB に触れる前に拒否する。
test "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d '{}' "$base_url/api/cash")" = 403
test "$(docker run --rm "$image" --unknown >/dev/null 2>&1; echo $?)" = 2
printf 'portfolio image OK: health, write protection, usage\n'
