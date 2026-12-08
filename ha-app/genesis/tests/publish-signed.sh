#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "$0")/../../.." && pwd)"
temp="$(mktemp -d)"
trap 'rm -rf "$temp"' EXIT
mkdir -p "$temp/bin"

cat > "$temp/bin/docker" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo "docker $*" >> "$FAKE_LOG"
if [[ "$1 ${2:-} ${3:-}" == 'buildx imagetools inspect' ]]; then
  if [[ "$4" == *":$VERSION" && "${5:-}" != --format && "${FAKE_VERSION_EXISTS:-0}" == 0 ]]; then
    exit 1
  fi
  if [[ "${5:-}" == --format ]]; then
    printf '{"digest":"sha256:%064d"}\n' 0
  fi
fi
MOCK
cat > "$temp/bin/cosign" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
echo "cosign $*" >> "$FAKE_LOG"
if [[ "$1" == verify && "${FAKE_VERIFY_FAIL:-0}" == 1 ]]; then
  exit 1
fi
MOCK
chmod +x "$temp/bin/docker" "$temp/bin/cosign"

export PATH="$temp/bin:$PATH"
export IMAGE='ghcr.io/elysium-a-s/os-genesis-pilot'
export VERSION='0.1.9'
export GITHUB_SHA='1234567890abcdef1234567890abcdef12345678'
export GITHUB_STEP_SUMMARY="$temp/summary"
export FAKE_LOG="$temp/log"

# A bad signature must stop before the version tag is published.
export FAKE_VERIFY_FAIL=1
if bash "$repo/ha-app/genesis/publish-signed.sh" > "$temp/stdout" 2>&1; then
  echo 'A failed verification was accepted' >&2
  exit 1
fi
! grep -q "docker push $IMAGE:$VERSION" "$FAKE_LOG"

# A valid signature promotes the exact tested image to the version tag.
: > "$FAKE_LOG"
unset FAKE_VERIFY_FAIL
if ! bash "$repo/ha-app/genesis/publish-signed.sh" > "$temp/stdout" 2>&1; then
  cat "$temp/stdout" >&2
  cat "$FAKE_LOG" >&2
  exit 1
fi
grep -q "cosign verify $IMAGE@sha256:" "$FAKE_LOG"
grep -q "docker push $IMAGE:$VERSION" "$FAKE_LOG"

# An existing version is kept intact.
: > "$FAKE_LOG"
export FAKE_VERSION_EXISTS=1
if ! bash "$repo/ha-app/genesis/publish-signed.sh" > "$temp/stdout" 2>&1; then
  cat "$temp/stdout" >&2
  exit 1
fi
! grep -q "docker push $IMAGE:$VERSION" "$FAKE_LOG"
echo 'Signed release gate passed'
