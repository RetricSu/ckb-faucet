#!/usr/bin/env bash
# Shared release gate for the official Pudge GHCR image (v0.1.10).
# Used by .github/workflows/faucet-release.yml before any registry write and
# available locally for dry-run validation:
#   bash faucet/scripts/verify-release-gate.sh --event local-check --tag v0.1.10
#
# Enforced invariants:
#   * Release entry: only a `push` event of the canonical annotated tag
#     `v0.1.10` (no workflow_dispatch, no faucet-v0.1.10, no prerelease/other tag).
#   * Cargo version: faucet/Cargo.toml `version` must equal the tag (0.1.10).
#   * Source commit: clean working tree; annotated tag exists at --tag-ref
#     (CI fetches the real remote tag object into an isolated ref because
#     actions/checkout can rewrite the runner-local refs/tags/<tag> to the
#     peeled commit); HEAD == tag commit == --expected-sha; tag commit is an
#     ancestor of origin/main.
#   * Remote uniqueness (--check-remote): ghcr.io/<repo>:v0.1.10 must be
#     confirmed absent; any registry/auth/network error fails closed.
set -euo pipefail

IMAGE="${FAUCET_GHCR_IMAGE:-ghcr.io/ckb-devrel/ckb-faucet}"
REQUIRED_TAG="v0.1.10"
EVENT_NAME=""
TAG=""
TAG_REF=""
MAIN_REF="origin/main"
EXPECTED_SHA=""
REQUIRE_ANNOTATED=0
CHECK_REMOTE=0
ALLOW_DIRTY=0

cleanup() {
  if [ -n "${TMP_META:-}" ]; then rm -f "$TMP_META"; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

usage() {
  cat <<'EOF'
Usage: bash faucet/scripts/verify-release-gate.sh --event EVENT --tag v0.1.10 [options]

Options:
  --event EVENT            Trigger event: 'push' (CI release) or 'local-check' (dry run)
  --tag TAG                Release tag (must be canonical v0.1.10)
  --tag-ref REF            Git ref to inspect for the tag (default: refs/tags/TAG; CI passes the isolated ref fetched from origin)
  --main-ref REF           Main branch ref for ancestry check (default: origin/main)
  --expected-sha SHA       Require HEAD to equal this commit (e.g. github.sha)
  --require-annotated-tag  Require an annotated Git tag (mandatory for --event push)
  --check-remote           Require remote <image>:v0.1.10 to be confirmed absent (mandatory for push)
  --allow-dirty            Allow uncommitted changes in local-check mode only
  -h, --help               Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --event|--tag|--tag-ref|--main-ref|--expected-sha)
      [ $# -ge 2 ] || { echo "$1 requires a value" >&2; exit 2; }
      case "$1" in
        --event) EVENT_NAME="$2" ;;
        --tag) TAG="$2" ;;
        --tag-ref) TAG_REF="$2" ;;
        --main-ref) MAIN_REF="$2" ;;
        --expected-sha) EXPECTED_SHA="$2" ;;
      esac
      shift 2 ;;
    --require-annotated-tag) REQUIRE_ANNOTATED=1; shift ;;
    --check-remote) CHECK_REMOTE=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

step() { echo; echo "===== $* ====="; }
fail() { echo "FAIL: $*" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
MANIFEST="$REPO_ROOT/faucet/Cargo.toml"
IMAGE="$(printf '%s' "$IMAGE" | tr '[:upper:]' '[:lower:]')"

step "1/4 Validate release entry"
[ -n "$EVENT_NAME" ] || fail "--event is required"
[ -n "$TAG" ] || fail "--tag is required"
if [ "$EVENT_NAME" = "push" ]; then
  [ "$REQUIRE_ANNOTATED" -eq 1 ] || fail "push releases require --require-annotated-tag"
  [ "$CHECK_REMOTE" -eq 1 ] || fail "push releases require --check-remote"
  [ "$ALLOW_DIRTY" -eq 0 ] || fail "--allow-dirty is never allowed for push releases"
elif [ "$EVENT_NAME" = "local-check" ]; then
  [ "$CHECK_REMOTE" -eq 0 ] || fail "--check-remote is only used for push releases"
else
  fail "event '$EVENT_NAME' cannot publish (manual workflow_dispatch and non-tag triggers are disabled)"
fi
[ "$TAG" = "$REQUIRED_TAG" ] \
  || fail "tag '$TAG' is not allowed; only canonical '$REQUIRED_TAG' can publish this release (faucet-* / prerelease / other tags rejected)"
if [ -z "$TAG_REF" ]; then TAG_REF="refs/tags/${TAG}"; fi
case "$TAG_REF" in
  "refs/tags/${TAG}"|"refs/faucet-release-gate/tags/${TAG}") ;;
  *) fail "--tag-ref must be refs/tags/${TAG} or refs/faucet-release-gate/tags/${TAG} (got '$TAG_REF')" ;;
esac

step "2/4 Validate Cargo version"
command -v cargo >/dev/null 2>&1 || fail "cargo is required to read faucet/Cargo.toml version"
command -v python3 >/dev/null 2>&1 || fail "python3 is required"
TMP_META="$(mktemp "${TMPDIR:-/tmp}/faucet-cargo-meta.XXXXXX.json")"
cargo metadata --offline --no-deps --format-version 1 --manifest-path "$MANIFEST" >"$TMP_META" 2>/dev/null \
  || fail "cargo metadata failed for $MANIFEST"
CARGO_VERSION="$(python3 -c 'import json,sys; p=[x["version"] for x in json.load(open(sys.argv[1]))["packages"] if x["name"]=="faucet"]; assert len(p)==1; print(p[0])' "$TMP_META")" \
  || fail "could not parse faucet package version"
[ "$TAG" = "v${CARGO_VERSION}" ] \
  || fail "release tag '$TAG' does not match faucet/Cargo.toml version '$CARGO_VERSION' (expected 'v${CARGO_VERSION}')"
echo "Cargo version $CARGO_VERSION matches $TAG"

step "3/4 Validate source commit"
cd "$REPO_ROOT"
if [ -n "$(git status --porcelain)" ]; then
  if [ "$ALLOW_DIRTY" -eq 1 ] && [ "$EVENT_NAME" = "local-check" ]; then
    echo "Warning: uncommitted changes present (allowed only for local-check)"
  else
    fail "working tree has uncommitted changes; release requires a clean committed tree"
  fi
fi
REVISION="$(git rev-parse HEAD)"
if [ "$EVENT_NAME" = "push" ] || git rev-parse --verify --quiet "${TAG_REF}^{commit}" >/dev/null 2>&1; then
  TAG_OBJECT="$(git rev-parse --verify "$TAG_REF" 2>/dev/null)" \
    || fail "tag $TAG ref '$TAG_REF' not found; fetch the remote tag first"
  TAG_TYPE="$(git cat-file -t "$TAG_REF" 2>/dev/null || true)"
  if [ "$REQUIRE_ANNOTATED" -eq 1 ]; then
    [ "$TAG_TYPE" = "tag" ] || fail "tag $TAG (ref $TAG_REF) must be an annotated tag (found '${TAG_TYPE:-missing}')"
  fi
  TAG_COMMIT="$(git rev-parse --verify "${TAG_REF}^{commit}" 2>/dev/null)" \
    || fail "tag $TAG (ref $TAG_REF) does not dereference to a commit"
  [ "$REVISION" = "$TAG_COMMIT" ] || fail "HEAD ($REVISION) does not match tag $TAG commit ($TAG_COMMIT)"
  git rev-parse --verify --quiet "${MAIN_REF}^{commit}" >/dev/null 2>&1 \
    || fail "main branch ref '$MAIN_REF' not found locally; fetch it first"
  git merge-base --is-ancestor "$TAG_COMMIT" "$MAIN_REF" \
    || fail "tag commit $TAG_COMMIT is not an ancestor of $MAIN_REF"
  echo "Source commit $REVISION matches tag $TAG object $TAG_OBJECT ($TAG_REF) on $MAIN_REF"
elif [ "$EVENT_NAME" = "local-check" ]; then
  echo "Tag $TAG not created at '$TAG_REF' yet; allowing local candidate build only (HEAD=$REVISION)"
else
  fail "tag $TAG not found at '$TAG_REF'; fetch the remote tag first"
fi
if [ -n "$EXPECTED_SHA" ]; then
  [ "$REVISION" = "$EXPECTED_SHA" ] || fail "HEAD ($REVISION) != expected sha ($EXPECTED_SHA)"
fi

if [ "$CHECK_REMOTE" -eq 1 ]; then
  step "4/4 Confirm remote version tag does not exist (fail closed)"
  bash "$SCRIPT_DIR/check-ghcr-tag-absent.sh" "${IMAGE}:${TAG}"
else
  step "4/4 Local check complete (remote check skipped)"
fi

if [ -n "${GITHUB_OUTPUT:-}" ]; then
  {
    echo "version=$TAG"
    echo "revision=$REVISION"
    echo "image=$IMAGE"
    echo "cargo_version=$CARGO_VERSION"
  } >> "$GITHUB_OUTPUT"
fi
echo "Release gate PASSED for ${IMAGE}:${TAG} (${REVISION})"
