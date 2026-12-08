#!/usr/bin/env bash
set -euo pipefail

# The image in genesis-ha-pilot:ci is the archive that passed the ARM64 smoke
# tests. Publish a commit tag first; only promote it to the Supervisor version
# after verifying a keyless signature for this exact registry digest.
: "${IMAGE:?missing IMAGE}"
: "${VERSION:?missing VERSION}"
: "${GITHUB_SHA:?missing GITHUB_SHA}"
: "${GITHUB_STEP_SUMMARY:?missing GITHUB_STEP_SUMMARY}"

commit="sha-${GITHUB_SHA::7}"
identity='https://github.com/Elysium-a-s/OS-Genesis/.github/workflows/ha-app.yml@refs/heads/main'
issuer='https://token.actions.githubusercontent.com'

registry_digest() {
  docker buildx imagetools inspect "$1" --format '{{json .Manifest}}' | jq -er '.digest'
}

docker tag genesis-ha-pilot:ci "$IMAGE:$commit"
docker push "$IMAGE:$commit"
digest="$(registry_digest "$IMAGE:$commit")"
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo 'Invalid image digest' >&2; exit 1; }
image_by_digest="$IMAGE@$digest"

cosign sign --yes "$image_by_digest"
cosign verify "$image_by_digest" \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer "$issuer" >/dev/null

echo "- overený podpis: \`$image_by_digest\`" >> "$GITHUB_STEP_SUMMARY"
echo "- značka commitu: \`$IMAGE:$commit\`" >> "$GITHUB_STEP_SUMMARY"

# A version already in GHCR is never overwritten. Supervisor updates by
# version, so a new release must increment config.yaml first.
if docker buildx imagetools inspect "$IMAGE:$VERSION" >/dev/null 2>&1; then
  echo "::warning::$IMAGE:$VERSION už v registri je; značka verzie sa neposunula. Pre vydanie zvýš version v ha-app/genesis/config.yaml."
  echo "- značka verzie \`$VERSION\` **neposunutá** (v registri už je)" >> "$GITHUB_STEP_SUMMARY"
  exit 0
fi

docker tag genesis-ha-pilot:ci "$IMAGE:$VERSION"
docker push "$IMAGE:$VERSION"
version_digest="$(registry_digest "$IMAGE:$VERSION")"
[[ "$version_digest" == "$digest" ]] || { echo 'Version tag points to a different digest' >&2; exit 1; }
echo "- vydaná značka: \`$IMAGE:$VERSION\`" >> "$GITHUB_STEP_SUMMARY"
