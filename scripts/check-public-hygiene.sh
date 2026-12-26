#!/usr/bin/env bash
set -euo pipefail

# Guard public OSS repo against personal agent names, hostnames, emails, and Tailscale addresses.
# Matches are checked across tracked files (excluding this script itself).
PATTERN='(bumble|honey|vm130|m5|paul@x\.net\.au|100\.[0-9]+\.[0-9]+\.[0-9]+|\.ts\.net)'

if git grep -n -I -i -E "$PATTERN" -- . ':!scripts/check-public-hygiene.sh'; then
  echo "ERROR: personal name, hostname, email, or Tailscale address found in public repo." >&2
  exit 1
fi

echo "check-public-hygiene: clean"
