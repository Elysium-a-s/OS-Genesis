#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
temp="$(mktemp -d)"
trap 'rm -rf "$temp"' EXIT
mkdir -p "$temp/bin"
cat > "$temp/bin/docker" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo "docker $*" >> "$FAKE_LOG"
if [[ "$1 ${2:-} ${3:-}" == 'buildx imagetools inspect' ]]; then
  printf '{"digest":"sha256:%064d"}\n' 0
fi
MOCK
cat > "$temp/bin/cosign" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo "cosign $*" >> "$FAKE_LOG"
[[ "${FAKE_VERIFY_FAIL:-0}" != 1 ]]
MOCK
chmod +x "$temp/bin/docker" "$temp/bin/cosign"
export PATH="$temp/bin:$PATH" FAKE_LOG="$temp/log"

export FAKE_VERIFY_FAIL=1
if bash "$repo/standalone/verify-image.sh" 0.1.10 > "$temp/output" 2>&1; then
  echo 'Invalid signature was accepted' >&2
  exit 1
fi
! grep -q '^docker pull ' "$FAKE_LOG"

unset FAKE_VERIFY_FAIL
: > "$FAKE_LOG"
ref="$(bash "$repo/standalone/verify-image.sh" 0.1.10)"
[[ "$ref" == ghcr.io/elysium-a-s/os-genesis-pilot@sha256:* ]]
grep -q "^cosign verify $ref " "$FAKE_LOG"
grep -q "^docker pull $ref$" "$FAKE_LOG"
! grep -q 'docker pull .*:0.1.10' "$FAKE_LOG"
echo 'Standalone image verification passed'
