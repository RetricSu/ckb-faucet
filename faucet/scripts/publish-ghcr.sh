#!/usr/bin/env bash
# Build and verify the official Pudge v0.1.1 release image locally.
#
# Local builds NEVER push to GHCR and NEVER create or move `:latest`.
# Remote publication is exclusively performed by .github/workflows/faucet-release.yml
# when the annotated `v0.1.1` tag (matching faucet/Cargo.toml, on origin/main)
# is pushed. Local `--push`, `--force-retag`, and `--no-latest` are rejected.
#
# Usage:
#   bash faucet/scripts/publish-ghcr.sh --version v0.1.1
#   bash faucet/scripts/publish-ghcr.sh --version v0.1.1 --allow-dirty   # local dev only
#
# Requires: Docker Buildx, git, python3, and cargo (for the loopback startup
# smoke test; pass --skip-startup-smoke only on minimal hosts without Rust).
set -euo pipefail

IMAGE="${FAUCET_GHCR_IMAGE:-ghcr.io/retricsu/ckb-faucet}"
VERSION=""
ALLOW_DIRTY=0
SKIP_SMOKE=0

usage() {
  cat <<'EOF'
Usage: bash faucet/scripts/publish-ghcr.sh --version v0.1.1 [options]

Options:
  --version TAG            Canonical first-release tag (must be v0.1.1)
  --image REF              Registry image (default: ghcr.io/retricsu/ckb-faucet)
  --allow-dirty            Allow local uncommitted build (still enforces Cargo version + image checks)
  --skip-startup-smoke     Skip loopback real-mode startup check (bare-start check still runs)
  -h, --help               Show this help

Note: --push, --force-retag and :latest are intentionally unsupported.
Publish only via: git tag -a v0.1.1 -m "Pudge dual-asset faucet v0.1.1" && git push origin v0.1.1
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version|--image)
      [ $# -ge 2 ] || { echo "$1 requires a value" >&2; exit 2; }
      case "$1" in
        --version) VERSION="$2" ;;
        --image) IMAGE="$2" ;;
      esac
      shift 2 ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    --skip-startup-smoke) SKIP_SMOKE=1; shift ;;
    --push|--force-retag|--no-latest)
      echo "FAIL: '$1' is disabled by the v0.1.1 first-release gate. Local scripts cannot push or overwrite GHCR tags or move :latest; publish only via the annotated v0.1.1 tag workflow." >&2
      exit 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$ROOT/.." && pwd)"
IMAGE="$(printf '%s' "$IMAGE" | tr '[:upper:]' '[:lower:]')"

step "1/4 Run release gate checks (Cargo version + source commit)"
GATE_ARGS=(--event local-check --tag "$VERSION" --main-ref "origin/main")
if [ "$ALLOW_DIRTY" -eq 1 ]; then
  GATE_ARGS+=(--allow-dirty)
fi
bash "$SCRIPT_DIR/verify-release-gate.sh" "${GATE_ARGS[@]}"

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

STUB_BIN=""
if [ "$SKIP_SMOKE" -eq 0 ]; then
  command -v cargo >/dev/null 2>&1 || fail "cargo is required for the startup smoke test (or pass --skip-startup-smoke)"
  step "2/4 Build loopback pudge_stub for startup verification"
  cargo build --offline --locked --features local-mock --manifest-path "$ROOT/Cargo.toml" --example pudge_stub
  STUB_BIN="$ROOT/target/debug/examples/pudge_stub"
else
  step "2/4 Skip loopback stub build (--skip-startup-smoke)"
fi

step "3/4 Build local single-arch release image (no :latest, no push)"
# Explicitly only :v0.1.1 and :sha-<short>; never tag or push :latest.
BUILD_TAGS=(-t "${IMAGE}:${VERSION}" -t "${IMAGE}:sha-${SHORT_SHA}")
docker buildx build \
  --load \
  "${BUILD_TAGS[@]}" \
  --build-arg "FAUCET_VERSION=${VERSION}" \
  --build-arg "FAUCET_REVISION=${REVISION}" \
  --build-arg "FAUCET_CREATED=${CREATED}" \
  --build-arg "FAUCET_SOURCE=${SOURCE_URL}" \
  "$ROOT"

step "4/4 Verify candidate image (OCI labels + real-only + startup)"
VERIFY_ARGS=(
  --image "${IMAGE}:${VERSION}"
  --version "$VERSION"
  --revision "$REVISION"
  --source "$SOURCE_URL"
  --created "$CREATED"
)
if [ -n "$STUB_BIN" ]; then
  VERIFY_ARGS+=(--stub-bin "$STUB_BIN")
fi
bash "$SCRIPT_DIR/verify-release-image.sh" "${VERIFY_ARGS[@]}"

echo
echo "Local candidate ready: ${IMAGE}:${VERSION} (sha-${SHORT_SHA}); :latest was not created or updated."
echo "To publish multi-arch (linux/amd64 + linux/arm64) to GHCR, push the annotated tag on origin/main:"
echo "  git tag -a ${VERSION} -m \"Pudge dual-asset faucet ${VERSION}\" && git push origin ${VERSION}"
