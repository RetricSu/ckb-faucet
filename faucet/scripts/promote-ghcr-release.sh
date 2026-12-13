#!/usr/bin/env bash
# Promote an already-verified immutable multi-arch GHCR manifest digest to
# the official v0.1.1 release tag (and sha-<short> tag).
#
# Refuses to write any official tag unless:
#   * --stage-evidence exists and matches the fresh stage re-verification
#     (index digest, revision, and per-platform manifest/config/layer digests);
#   * the staged manifest at <image>@<digest> still passes stage verification
#     (linux/amd64 + linux/arm64, OCI labels, per-platform manifest/config/
#     layer digests) and the official tag is still absent;
#   * after `imagetools create`, the official tag resolves to the exact same
#     index digest and identical per-platform manifest/config/layer digests.
set -euo pipefail

IMAGE=""
TAG="v0.1.1"
DIGEST=""
REVISION=""
SOURCE=""
SHORT_SHA=""
STAGE_EVIDENCE=""
EVIDENCE_OUT=""

usage() {
  cat <<'EOF'
Usage: bash faucet/scripts/promote-ghcr-release.sh \
  --image REF --digest sha256:... --revision FULL_SHA --source HTTPS_URL \
  --short-sha SHORT --stage-evidence stage-evidence.json --evidence-out release-evidence.json
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --image|--tag|--digest|--revision|--source|--short-sha|--stage-evidence|--evidence-out)
      [ $# -ge 2 ] || { echo "$1 requires a value" >&2; exit 2; }
      case "$1" in
        --image) IMAGE="$2" ;;
        --tag) TAG="$2" ;;
        --digest) DIGEST="$2" ;;
        --revision) REVISION="$2" ;;
        --source) SOURCE="$2" ;;
        --short-sha) SHORT_SHA="$2" ;;
        --stage-evidence) STAGE_EVIDENCE="$2" ;;
        --evidence-out) EVIDENCE_OUT="$2" ;;
      esac
      shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

fail() { echo "FAIL: $*" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
IMAGE="$(printf '%s' "$IMAGE" | tr '[:upper:]' '[:lower:]')"
[ "$TAG" = "v0.1.1" ] || fail "only canonical v0.1.1 may be promoted"
[ -n "$IMAGE" ] && [ -n "$DIGEST" ] && [ -n "$REVISION" ] && [ -n "$SOURCE" ] && [ -n "$STAGE_EVIDENCE" ] && [ -n "$EVIDENCE_OUT" ] \
  || { usage >&2; fail "missing required arguments"; }
if [ -z "$SHORT_SHA" ]; then SHORT_SHA="$(printf '%s' "$REVISION" | cut -c1-7)"; fi

echo "===== Re-verify staged immutable artifact before promotion ====="
RECHECK_EVIDENCE="$(mktemp "${TMPDIR:-/tmp}/faucet-stage-recheck.XXXXXX.json")"
trap 'rm -f "$RECHECK_EVIDENCE"' EXIT
python3 "$SCRIPT_DIR/verify_ghcr_manifest.py" \
  --phase stage \
  --image "$IMAGE" \
  --tag "$TAG" \
  --digest "$DIGEST" \
  --version "$TAG" \
  --revision "$REVISION" \
  --source "$SOURCE" \
  --evidence-out "$RECHECK_EVIDENCE"

[ -f "$STAGE_EVIDENCE" ] || fail "--stage-evidence file not found: $STAGE_EVIDENCE"
python3 - "$STAGE_EVIDENCE" "$RECHECK_EVIDENCE" <<'EOF'
import json, sys
orig, recheck = (json.load(open(f, encoding="utf-8")) for f in sys.argv[1:3])
if orig.get("digest") != recheck.get("digest") or orig.get("revision") != recheck.get("revision"):
    raise SystemExit("FAIL: input stage evidence digest/revision differs from pre-promotion re-verification")
recheck_plats = {p["platform"]: p for p in recheck.get("platforms", [])}
orig_plats = {p["platform"]: p for p in orig.get("platforms", [])}
if set(orig_plats) != set(recheck_plats):
    raise SystemExit(f"FAIL: stage evidence platforms {sorted(orig_plats)} != re-verified {sorted(recheck_plats)}")
for plat_name, plat in orig_plats.items():
    cur = recheck_plats[plat_name]
    for field in ("manifest_digest", "config_digest", "layer_digests"):
        if plat.get(field) != cur.get(field):
            raise SystemExit(
                f"FAIL: {plat_name} {field} changed before promotion "
                f"({plat.get(field)} != {cur.get(field)})"
            )
EOF

echo "===== Confirm official tag ${IMAGE}:${TAG} is still absent ====="
bash "$SCRIPT_DIR/check-ghcr-tag-absent.sh" "${IMAGE}:${TAG}"

echo "===== Promote verified immutable digest to ${TAG} and sha-${SHORT_SHA} ====="
# No rebuild and no :latest tag; imagetools create copies the exact manifest
# bytes so the published tag digest equals the verified staged digest.
docker buildx imagetools create \
  --progress plain \
  -t "${IMAGE}:${TAG}" \
  -t "${IMAGE}:sha-${SHORT_SHA}" \
  "${IMAGE}@${DIGEST}"

echo "===== Verify promoted tag and bind per-platform digests to stage ====="
python3 "$SCRIPT_DIR/verify_ghcr_manifest.py" \
  --phase publish \
  --image "$IMAGE" \
  --tag "$TAG" \
  --digest "$DIGEST" \
  --version "$TAG" \
  --revision "$REVISION" \
  --source "$SOURCE" \
  --stage-evidence "$STAGE_EVIDENCE" \
  --evidence-out "$EVIDENCE_OUT"
