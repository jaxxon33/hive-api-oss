#!/usr/bin/env bash
# Side-by-side check before cutting over from buzz-ui: fetch the same
# read-only endpoints from both servers and diff the JSON (generatedAt,
# refreshedAt and collectedAt are ignored). Needs curl and jq.
#
#   scripts/compare-with-buzz-ui.sh http://127.0.0.1:3100 http://127.0.0.1:3101
#
# Arguments: <buzz-ui base URL> <hive-api base URL>. Paths with side effects
# are not touched. Run hive-api against a *copy* of buzz-ui's state directory
# until takeover: owner-signed requests write its replay cache.
# Besides the fixed paths, it compares one real thread (the newest root in
# buzz-ui's triage) and that thread's project members. Expected differences:
# /api/version, and /api/triage's `channels` also lists projects that have no
# threads (hive-api only). /api/usage calls the providers on both sides, so
# readings taken seconds apart can differ.
set -euo pipefail

old="${1:?buzz-ui base URL}"
new="${2:?hive-api base URL}"
status=0

newest="$(curl -fsS -H 'accept-encoding: identity' "$old/api/triage?view=compact" | jq -c '.threads | max_by(.lastAt) // {}')"
root="$(jq -r '.rootId // empty' <<<"$newest")"
channel="$(jq -r '.channelId // empty' <<<"$newest")"

paths=("/api/triage" "/api/triage?view=compact" "/api/triage?summary=1" "/api/chat/config" "/api/agents" "/api/gx10/system" "/api/usage")
if [ -n "$root" ]; then paths+=("/api/triage/thread?root=$root"); fi
if [ -n "$channel" ]; then paths+=("/api/channels/$channel/members"); fi

for path in "${paths[@]}"; do
  a="$(curl -fsS -H 'accept-encoding: identity' "$old$path" | jq -S 'del(.generatedAt, .refreshedAt, .collectedAt)')"
  b="$(curl -fsS -H 'accept-encoding: identity' "$new$path" | jq -S 'del(.generatedAt, .refreshedAt, .collectedAt)')"
  if diff <(printf '%s\n' "$a") <(printf '%s\n' "$b") >/dev/null; then
    echo "same     $path"
  else
    echo "DIFFERS  $path"
    diff <(printf '%s\n' "$a") <(printf '%s\n' "$b") | head -20 || true
    status=1
  fi
done
exit $status
