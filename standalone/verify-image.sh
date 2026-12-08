#!/usr/bin/env bash
set -euo pipefail

# Resolve a release tag once, verify the publisher of that digest, then pull
# the same immutable manifest. The installer must start only this digest.
version="${1:?usage: verify-image.sh VERSION}"
image='ghcr.io/elysium-a-s/os-genesis-pilot'
identity='https://github.com/Elysium-a-s/OS-Genesis/.github/workflows/ha-app.yml@refs/heads/main'
issuer='https://token.actions.githubusercontent.com'

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'Invalid version' >&2; exit 1; }
digest="$(docker buildx imagetools inspect "$image:$version" --format '{{json .Manifest}}' | jq -er '.digest')"
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo 'Invalid image digest' >&2; exit 1; }
ref="$image@$digest"

cosign verify "$ref" \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" >/dev/null
docker pull "$ref" >/dev/null

# Ensure Docker's local store contains the exact manifest that was verified.
docker image inspect "$ref" >/dev/null
printf '%s\n' "$ref"
