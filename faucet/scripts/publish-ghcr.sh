#!/usr/bin/env bash
# Build (and optionally push) the official Pudge release image to GitHub
# Container Registry (ghcr.io/retricsu/ckb-faucet).
#
# Default mode builds + verifies a single-arch local image without touching
# the remote registry:
#   bash faucet/scripts/publish-ghcr.sh --version v0.1.0
#
# Push a multi-arch release manifest (linux/amd64 + linux/arm64) to GHCR:
#   gh auth refresh -h github.com -s write:packages   # one-time PAT scope grant
#   bash faucet/scripts/publish-ghcr.sh --version v0.1.0 --push
#
# Non-interactive CI / token injection (token is piped to docker login stdin
# inside a temporary DOCKER_CONFIG that is deleted on exit):
#   GHCR_USER=RetricSu GHCR_TOKEN=<pat-with-write:packages> \
#     bash faucet/scripts/publish-ghcr.sh --version v0.1.0 --push
#
# Requires: Docker Buildx, git, curl, python3; `gh` CLI (unless GHCR_USER + GHCR_TOKEN are set).
set -euo pipefail

IMAGE="${FAUCET_GHCR_IMAGE:-ghcr.io/retricsu/ckb-faucet}"
VERSION=""
PLATFORMS="linux/amd64,linux/arm64"
PUSH=0
LATEST=1
ALLOW_DIRTY=0
FORCE_RETAG=0

cleanup() {
  if [ -n "${TMP_DOCKER_CONFIG:-}" ]; then
    rm -rf "$TMP_DOCKER_CONFIG"
  fi
  if [ -n "${TMP_META:-}" ]; then
    rm -f "$TMP_META"
  fi
}
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Usage: bash faucet/scripts/publish-ghcr.sh --version vX.Y.Z [options]

Options:
  --version TAG       Release version (vX.Y.Z or faucet-vX.Y.Z; required)
  --image REF         Registry image (default: ghcr.io/retricsu/ckb-faucet)
  --platforms LIST    Target platforms for --push (default: linux/amd64,linux/arm64)
  --push              Push multi-arch manifest to GHCR (requires clean committed tree)
  --no-latest         Do not move the :latest tag when pushing a stable release
  --force-retag       Allow overwriting an existing remote version tag (default: refuse)
  --allow-dirty       Allow local (non-push) build from an uncommitted tree
  -h, --help          Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version|--image|--platforms)
      [ $# -ge 2 ] || { echo "$1 requires a value" >&2; exit 2; }
      case "$1" in
        --version) VERSION="$2" ;;
        --image) IMAGE="$2" ;;
        --platforms) PLATFORMS="$2" ;;
      esac
      shift 2 ;;
    --push) PUSH=1; shift ;;
    --no-latest) LATEST=0; shift ;;
    --force-retag) FORCE_RETAG=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# Normalize `faucet-v0.1.0` -> `v0.1.0` (matches .github/workflows/faucet-release.yml).
VERSION="${VERSION#faucet-}"
[[ "$VERSION" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$ ]] \
  || fail "invalid or missing --version '$VERSION' (expected Docker-safe SemVer vX.Y.Z[-prerelease])"
[ "${#VERSION}" -le 128 ] || fail "--version exceeds Docker's 128-char tag limit"
IMAGE="$(printf '%s' "$IMAGE" | tr '[:upper:]' '[:lower:]')"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO_ROOT="$(cd "$ROOT/.." && pwd)"
REVISION="$(git -C "$REPO_ROOT" rev-parse HEAD)"
SHORT_SHA="$(git -C "$REPO_ROOT" rev-parse --short=7 HEAD)"
CREATED="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
SOURCE_URL="$(git -C "$REPO_ROOT" remote get-url origin 2>/dev/null || echo https://github.com/RetricSu/ckb-faucet)"
SOURCE_URL="${SOURCE_URL%.git}"
case "$SOURCE_URL" in
  git@*:*) SOURCE_URL="${SOURCE_URL#git@}"; SOURCE_URL="https://${SOURCE_URL/://}" ;;
  ssh://git@*) SOURCE_URL="https://${SOURCE_URL#ssh://git@}" ;;
esac
[[ "$SOURCE_URL" == https://* ]] || fail "could not normalize origin remote '$SOURCE_URL' to an https:// OCI source URL"

if [ -n "$(git -C "$REPO_ROOT" status --porcelain)" ]; then
  if [ "$PUSH" -eq 1 ] || [ "$ALLOW_DIRTY" -eq 0 ]; then
    fail "working tree has uncommitted changes; commit/stash first (use --allow-dirty only for local verification builds)"
  fi
fi

if [ "$PUSH" -eq 1 ]; then
  step "1/4 Verify GHCR credentials (write:packages) before building"
  TMP_DOCKER_CONFIG="$(mktemp -d "${TMPDIR:-/tmp}/faucet-docker-cfg.XXXXXX")"
  chmod 700 "$TMP_DOCKER_CONFIG"
  if [ -n "${GHCR_TOKEN:-}" ]; then
    if [ -z "${GHCR_USER:-}" ]; then
      GHCR_USER="$(curl -fsS --max-time 15 -H "Authorization: Bearer ${GHCR_TOKEN}" https://api.github.com/user 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("login", ""))' 2>/dev/null || true)"
    fi
  elif command -v gh >/dev/null 2>&1; then
    SCOPES="$(gh api /user -i 2>/dev/null | tr -d '\r' | awk 'tolower($1)=="x-oauth-scopes:" {sub(/^[^:]*:[[:space:]]*/, ""); print}' || true)"
    if [ -n "$SCOPES" ]; then
      printf '%s' "$SCOPES" | tr ',' '\n' | tr -d ' ' | grep -qx 'write:packages' \
        || fail "gh token scopes lack write:packages. Run: gh auth refresh -h github.com -s write:packages"
    fi
    GHCR_USER="$(gh api /user --jq .login)"
    GHCR_TOKEN="$(gh auth token)"
  else
    fail "set GHCR_USER + GHCR_TOKEN (PAT with write:packages) or install/login gh CLI"
  fi
  [ -n "$GHCR_USER" ] || fail "could not resolve GHCR username; set GHCR_USER explicitly"
  # Pipe token to stdin; store the resulting auth only in the temporary DOCKER_CONFIG.
  printf '%s\n' "$GHCR_TOKEN" | DOCKER_CONFIG="$TMP_DOCKER_CONFIG" docker login ghcr.io -u "$GHCR_USER" --password-stdin >/dev/null
  unset GHCR_TOKEN
  echo "Logged in to ghcr.io as $GHCR_USER (ephemeral DOCKER_CONFIG)"
  if [ "$FORCE_RETAG" -eq 0 ]; then
    if DOCKER_CONFIG="$TMP_DOCKER_CONFIG" docker buildx imagetools inspect "${IMAGE}:${VERSION}" >/dev/null 2>&1; then
      fail "remote tag ${IMAGE}:${VERSION} already exists; bump the version (or pass --force-retag to intentionally overwrite)"
    fi
  fi
else
  step "1/4 Local build mode (no GHCR login or remote push)"
fi

BUILD_TAGS=(-t "${IMAGE}:${VERSION}" -t "${IMAGE}:sha-${SHORT_SHA}")
# Pre-releases (vX.Y.Z-*) and snapshots never move :latest, matching faucet-release.yml.
if [ "$LATEST" -eq 1 ] && [[ "$VERSION" != *-* ]]; then
  BUILD_TAGS+=(-t "${IMAGE}:latest")
fi

META_ARGS=(
  --build-arg "FAUCET_VERSION=${VERSION}"
  --build-arg "FAUCET_REVISION=${REVISION}"
  --build-arg "FAUCET_CREATED=${CREATED}"
  --build-arg "FAUCET_SOURCE=${SOURCE_URL}"
)

if [ "$PUSH" -eq 1 ]; then
  step "2/4 Build & push multi-arch release image ($PLATFORMS)"
  TMP_META="$(mktemp "${TMPDIR:-/tmp}/faucet-ghcr-meta.XXXXXX.json")"
  CACHE_ARGS=()
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
    CACHE_ARGS=(--cache-from "type=gha,scope=faucet-release")
  fi
  DOCKER_CONFIG="$TMP_DOCKER_CONFIG" docker buildx build \
    --platform "$PLATFORMS" \
    "${BUILD_TAGS[@]}" \
    "${META_ARGS[@]}" \
    --provenance=true \
    --sbom=true \
    ${CACHE_ARGS[@]+"${CACHE_ARGS[@]}"} \
    --metadata-file "$TMP_META" \
    --push \
    "$ROOT"
  DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["containerimage.digest"])' "$TMP_META")"
  echo "Pushed ${IMAGE}:${VERSION}@${DIGEST}"
  echo "Immutable pull: docker pull ${IMAGE}@${DIGEST}"
else
  step "2/4 Build local single-arch release image (${IMAGE}:${VERSION})"
  docker buildx build \
    --load \
    "${BUILD_TAGS[@]}" \
    "${META_ARGS[@]}" \
    "$ROOT"

  step "3/4 Verify OCI labels and real-only binary boundary"
  ACTUAL_VER="$(docker image inspect "${IMAGE}:${VERSION}" --format '{{ index .Config.Labels "org.opencontainers.image.version" }}')"
  ACTUAL_REV="$(docker image inspect "${IMAGE}:${VERSION}" --format '{{ index .Config.Labels "org.opencontainers.image.revision" }}')"
  ACTUAL_SRC="$(docker image inspect "${IMAGE}:${VERSION}" --format '{{ index .Config.Labels "org.opencontainers.image.source" }}')"
  [ "$ACTUAL_VER" = "$VERSION" ] || fail "image version label '$ACTUAL_VER' != '$VERSION'"
  [ "$ACTUAL_REV" = "$REVISION" ] || fail "image revision label '$ACTUAL_REV' != '$REVISION'"
  case "$ACTUAL_SRC" in https://*) ;; *) fail "image source label '$ACTUAL_SRC' is not an https:// URL" ;; esac
  IMG_HELP="$(docker run --rm "${IMAGE}:${VERSION}" --help)"
  echo "$IMG_HELP" | grep -qi "real Pudge" || fail "image --help does not advertise real Pudge mode"
  ! echo "$IMG_HELP" | grep -qi "mock" || fail "release image --help exposes mock options"
  set +e
  docker run --rm "${IMAGE}:${VERSION}" >/dev/null 2>&1
  BARE_CODE=$?
  set -e
  [ "$BARE_CODE" -ne 0 ] || fail "release image started without explicit DB/secrets (must fail closed)"
  echo "Verified: version=$ACTUAL_VER revision=$ACTUAL_REV bare_start_exit=$BARE_CODE"
fi

step "4/4 Next steps"
if [ "$PUSH" -eq 1 ]; then
  echo "Published: ${IMAGE}:${VERSION} (${PLATFORMS})"
  echo "Note: first-time GHCR packages are private by default. Set package visibility to Public (or log in on the deploy host with read:packages) before 'docker compose pull'."
else
  echo "Local image ready: ${IMAGE}:${VERSION}"
  echo "To publish multi-arch to GHCR: bash faucet/scripts/publish-ghcr.sh --version ${VERSION} --push"
fi
