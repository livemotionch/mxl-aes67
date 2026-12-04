#!/usr/bin/env bash
# CI on the build VM (lmjob, .lmjob.yml): the image into our private registry.
#
#   push to main    registry.apps2.livemotion.ch/livemotion/lm-mxl-aes67:git-<sha7>
#   tag vX.Y.Z      registry.apps2.livemotion.ch/livemotion/lm-mxl-aes67:X.Y.Z (never pushed twice)
#
# Built with buildkit (BUILDKIT_HOST from lmjob). Tests
# stay minimal: the Dockerfile's own ldd checks. Secrets: REGISTRY_USER (ci-images),
# REGISTRY_PASSWORD.
set -euo pipefail
cd "$(dirname "$0")/../.."
REGISTRY=registry.apps2.livemotion.ch
REPO=livemotion/lm-mxl-aes67
BUILDKIT_VERSION=v0.35.1
BUILDCTL=/cache/tools/buildkit-$BUILDKIT_VERSION/bin/buildctl
log() { printf '\033[1m==> %s\033[0m\n' "$*" >&2; }

if [ ! -x "$BUILDCTL" ]; then
  mkdir -p "$(dirname "$(dirname "$BUILDCTL")")"
  curl -fsSL "https://github.com/moby/buildkit/releases/download/$BUILDKIT_VERSION/buildkit-$BUILDKIT_VERSION.linux-amd64.tar.gz" |
    tar -xz -C "$(dirname "$(dirname "$BUILDCTL")")" bin/buildctl
fi

commit=$(git rev-parse HEAD)
branch=${LMJOB_BRANCH:-}
if [[ $branch =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
  tag=${BASH_REMATCH[1]} version=$tag
else
  tag=git-${commit:0:7} version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)+git.${commit:0:7}
fi
image=$REGISTRY/$REPO:$tag

push=false
if [ -n "${REGISTRY_PASSWORD:-}" ]; then
  code=$(printf 'user = "%s:%s"\n' "$REGISTRY_USER" "$REGISTRY_PASSWORD" |
    curl -s -K - -o /dev/null -w '%{http_code}' -I \
      -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json' \
      "https://$REGISTRY/v2/$REPO/manifests/$tag" || echo 000)
  case "$code" in
    200) log "$image exists already: a tag is never pushed twice"; exit 0 ;;
    404) push=true ;;
    *) log "warning: the registry answered HTTP $code for $REGISTRY_USER (zot users applied? lm-infra registry.yml): build only" ;;
  esac
else
  log "warning: no REGISTRY_PASSWORD: build only"
fi

cfg=$(mktemp -d)
trap 'rm -rf "$cfg"' EXIT
if [ "$push" = true ]; then
  auth=$(printf '%s:%s' "$REGISTRY_USER" "$REGISTRY_PASSWORD" | base64 -w0)
  printf '{"auths":{"%s":{"auth":"%s"}}}\n' "$REGISTRY" "$auth" > "$cfg/config.json"
fi
log "image $image (push: $push)"
DOCKER_CONFIG=$cfg "$BUILDCTL" build --progress plain --frontend dockerfile.v0 \
  --local context=. --local dockerfile=docker \
  --opt build-arg:VERSION="$version" \
  --opt label:org.opencontainers.image.revision="$commit" \
  --opt label:org.opencontainers.image.source=https://github.com/livemotionch/mxl-aes67 \
  --output "type=image,name=$image,push=$push"
[ "$push" = true ] && log "pushed $image" || log "built $image (not pushed)"
