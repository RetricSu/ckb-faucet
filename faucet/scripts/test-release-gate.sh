#!/usr/bin/env bash
# Offline synthetic verification of the v0.1.10 GHCR release gate.
#
# Covers (no GHCR push, no real credentials, no external network):
#   A. Fail-closed remote tag check + published manifest verification against
#      a loopback mock OCI registry using real `docker buildx imagetools`.
#   B. Gate success path + rejections: existing remote tag, unreliable
#      absence (403/401/timeout), Cargo mismatch, dirty tree, lightweight tag,
#      commit not on main, workflow_dispatch / faucet-* / prerelease / dirty push.
#   C. Candidate image verification + local --push / --force-retag /
#      --no-latest bypass rejection.
#   D. Workflow static invariants: tag-only v0.1.10 trigger, no
#      workflow_dispatch, no :latest tag, gate/verify before push, and
#      cancel-in-progress: false.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/faucet-gate-test.XXXXXX")"
PIDS=()
cleanup() {
  local code=$?
  trap - EXIT INT TERM
  for pid in ${PIDS[@]+"${PIDS[@]}"}; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "$TMP"
  exit "$code"
}
trap cleanup EXIT INT TERM

PASS_COUNT=0
step() { echo; echo "===== $* ====="; }
ok() { PASS_COUNT=$((PASS_COUNT + 1)); echo "PASS [$PASS_COUNT]: $1"; }
expect_fail() {
  local desc="$1"
  shift
  if "$@" >"$TMP/last.log" 2>&1; then
    cat "$TMP/last.log" >&2
    echo "FAIL: expected failure but succeeded: $desc" >&2
    exit 1
  fi
  ok "$desc"
}

# --- A. Loopback mock OCI registry (served to real docker buildx imagetools) ---
REGISTRY_JSON="$TMP/registry.json"
python3 - "$REGISTRY_JSON" <<'EOF'
import hashlib, json, sys
out = sys.argv[1]
def blob(obj):
    raw = json.dumps(obj, separators=(",", ":")).encode()
    return "sha256:" + hashlib.sha256(raw).hexdigest(), raw
def manifest(arch, rev):
    labels = {
        "org.opencontainers.image.title": "Pudge Dual-Asset Faucet",
        "org.opencontainers.image.version": "v0.1.10",
        "org.opencontainers.image.revision": rev,
        "org.opencontainers.image.source": "https://github.com/ckb-devrel/ckb-faucet",
        "org.opencontainers.image.created": "2026-12-13T05:00:00Z",
    }
    cfg_d, cfg_b = blob({"architecture": arch, "os": "linux", "config": {"Labels": labels}})
    man_d, man_b = blob({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json", "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cfg_d, "size": len(cfg_b)}, "layers": []})
    entry = {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": man_d, "size": len(man_b), "platform": {"os": "linux", "architecture": arch}}
    return man_d, man_b, cfg_d, cfg_b, entry

def index(entries):
    return blob({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": entries})

rev = "a" * 40
m1, b1, c1, cb1, e1 = manifest("amd64", rev)
m2, b2, c2, cb2, e2 = manifest("arm64", rev)
att_m, att_b, att_c, att_cb, att_e = manifest("unknown", rev)
att_e["platform"]["os"] = "unknown"
att_e["annotations"] = {
    "vnd.docker.reference.type": "attestation-manifest",
    "vnd.docker.reference.digest": m1,
}
idx_d, idx_b = index([e1, att_e])
arm_idx_d, arm_idx_b = index([e2])
dual_idx_d, dual_idx_b = index([e1, e2])
bad_m, bad_b, bad_c, bad_cb, bad_e = manifest("amd64", "b" * 40)
bad_idx_d, bad_idx_b = index([bad_e])

manifests = {
    "v0.1.10": idx_b, idx_d: idx_b,
    m1: b1, att_m: att_b,
}
blobs = {c1: cb1, c2: cb2, att_c: att_cb, bad_c: bad_cb}
staged_only = {idx_d: idx_b, m1: b1, att_m: att_b}
repos = {
    "ckb-faucet": manifests,
    "ckb-faucet-moved": dict(manifests, latest=idx_b),
    "ckb-faucet-arm": {"v0.1.10": arm_idx_b, arm_idx_d: arm_idx_b, m2: b2},
    "ckb-faucet-existing": {"v0.1.10": dual_idx_b, dual_idx_d: dual_idx_b, m1: b1, m2: b2},
    "ckb-faucet-bad-rev": {"v0.1.10": bad_idx_b, bad_idx_d: bad_idx_b, bad_m: bad_b},
    "ckb-faucet-promote": dict(staged_only),
    "ckb-faucet-promote-fresh": dict(staged_only),
    "ckb-faucet-tampered": {bad_idx_d: bad_idx_b, bad_m: bad_b},
    "ckb-faucet-runtime-fail": dict(staged_only),
}
media = {}
for repo in repos.values():
    for ref, raw in repo.items():
        media[hashlib.sha256(raw).hexdigest()] = (
            "application/vnd.oci.image.index.v1+json" if b'"manifests"' in raw else "application/vnd.oci.image.manifest.v1+json"
        )
json.dump({
    "digest": idx_d,
    "bad_rev_digest": bad_idx_d,
    "arm_only_digest": arm_idx_d,
    "existing_digest": dual_idx_d,
    "repos": {k: {ref: raw.decode() for ref, raw in v.items()} for k, v in repos.items()},
    "blobs": {k: v.decode() for k, v in blobs.items()},
    "media": media,
}, open(out, "w"))
EOF

cat > "$TMP/mock_registry.py" <<'EOF'
import hashlib, json, os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
store = json.load(open(sys.argv[1]))
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self): self.serve(True)
    def do_HEAD(self): self.serve(False)
    def serve(self, body):
        path = self.path.split("?", 1)[0]
        parts = path.split("/")
        if path == "/v2/":
            self.send_response(200); self.send_header("Docker-Distribution-API-Version", "registry/2.0"); self.end_headers(); return
        if len(parts) == 5 and parts[1] == "v2" and parts[2] in store["repos"]:
            repo = parts[2]
            if parts[3] == "manifests" and parts[4] in store["repos"][repo]:
                raw = store["repos"][repo][parts[4]].encode()
                digest = "sha256:" + hashlib.sha256(raw).hexdigest()
                self.send_response(200)
                self.send_header("Content-Type", store["media"][digest[7:]])
                self.send_header("Docker-Content-Digest", digest)
                self.send_header("Content-Length", str(len(raw))); self.end_headers()
                if body: self.wfile.write(raw)
                return
            if parts[3] == "blobs" and parts[4] in store["blobs"]:
                raw = store["blobs"][parts[4]].encode()
                self.send_response(200); self.send_header("Content-Type", "application/octet-stream"); self.send_header("Content-Length", str(len(raw))); self.end_headers()
                if body: self.wfile.write(raw)
                return
        self.send_response(404); self.send_header("Content-Type", "application/json"); self.end_headers()
        if body: self.wfile.write(b'{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}')
    def do_PUT(self):
        parts = self.path.split("?", 1)[0].split("/")
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        with open(sys.argv[3], "a") as log:
            log.write(self.path + "\n")
        if len(parts) == 5 and parts[1] == "v2" and parts[2] in store["repos"] and parts[3] == "manifests":
            digest = "sha256:" + hashlib.sha256(raw).hexdigest()
            store["repos"][parts[2]][parts[4]] = raw.decode()
            store["repos"][parts[2]][digest] = raw.decode()
            store["media"][digest[7:]] = self.headers.get("Content-Type", "application/vnd.oci.image.index.v1+json")
            self.send_response(201); self.send_header("Docker-Content-Digest", digest); self.end_headers(); return
        self.send_response(404); self.end_headers()
srv = HTTPServer(("127.0.0.1", 0), H)
open(sys.argv[2], "w").write(str(srv.server_address[1]))
srv.serve_forever()
EOF
python3 "$TMP/mock_registry.py" "$REGISTRY_JSON" "$TMP/registry.port" "$TMP/registry-puts.log" &
PIDS+=("$!")
for _ in $(seq 1 40); do [ -s "$TMP/registry.port" ] && break; sleep 0.1; done
REG_PORT="$(cat "$TMP/registry.port")"
LOCAL_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet"
MOVED_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet-moved"
PROMOTE_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet-promote"
PROMOTE_FRESH_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet-promote-fresh"
TAMPERED_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet-tampered"
EXISTING_IMAGE="127.0.0.1:${REG_PORT}/ckb-faucet-existing"
DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "$REGISTRY_JSON")"
BAD_REV_DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["bad_rev_digest"])' "$REGISTRY_JSON")"
ARM_ONLY_DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["arm_only_digest"])' "$REGISTRY_JSON")"
EXISTING_DIGEST="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["existing_digest"])' "$REGISTRY_JSON")"
REV="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
GOOD_LABELS='{"org.opencontainers.image.title":"Pudge","org.opencontainers.image.version":"v0.1.10","org.opencontainers.image.revision":"'"$REV"'","org.opencontainers.image.source":"https://github.com/ckb-devrel/ckb-faucet","org.opencontainers.image.created":"2026-12-13T05:00:00Z"}'

# Mock docker for auth/timeout failures, runtime pre-check failures and
# synthetic candidate image tests. Created before section A so the runtime
# pre-check gate test below exercises the real fail-closed startup path.
mkdir -p "$TMP/mock-bin"
cat > "$TMP/mock-bin/docker" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
  buildx)
    case "${MOCK_TAG_MODE:-notfound}" in
      exists) echo "Name: $5"; exit 0 ;;
      notfound) echo "ERROR: $5: not found" >&2; exit 1 ;;
      *) echo "ERROR: failed to authorize: ${MOCK_TAG_MODE}" >&2; exit 1 ;;
    esac ;;
  image)
    if [[ " $* " == *RepoDigests* ]]; then echo "${MOCK_REPO_DIGESTS:-[]}";
    elif [ -n "${MOCK_LABELS_JSON:-}" ]; then echo "$MOCK_LABELS_JSON"; else echo '{}'; fi ;;
  network)
    echo "172.17.0.1" ;;
  run)
    if [ "${2:-}" = "-d" ]; then echo "docker $*" >> "${MOCK_DOCKER_LOG:-/dev/null}"; echo "deadbeefcafe"; exit 0; fi
    shift
    while [ "${1:-}" = "--rm" ] || [ "${1:-}" = "-e" ]; do
      if [ "$1" = "-e" ]; then shift 2; else shift; fi
    done
    if [ "${2:-}" = "--help" ] || [ "${1:-}" = "--help" ]; then printf '%s\n' "${MOCK_HELP_TEXT:-real Pudge faucet}"; exit 0; fi
    echo "bare-run" >> "${MOCK_DOCKER_LOG:-/dev/null}"
    exit "${MOCK_BARE_EXIT:-1}" ;;
  ps) echo "deadbeefcafe" ;;
  port) echo "127.0.0.1:18080" ;;
  stop) exit 0 ;;
esac
exit 0
EOF
cat > "$TMP/mock-bin/uname" <<'EOF'
#!/usr/bin/env bash
if [ "${MOCK_UNAME:-}" = "Linux" ]; then echo "Linux"; else /usr/bin/uname "$@"; fi
EOF
cat > "$TMP/mock-bin/stat" <<'EOF'
#!/usr/bin/env bash
if [ "${MOCK_UNAME:-}" = "Linux" ]; then
  if [ "${1:-}" = "-c" ]; then echo "600"; exit 0; fi
  # Mimic GNU stat: -f means --file-system and prints unknown %Lp with exit 0.
  echo "%Lp"; exit 0
fi
/usr/bin/stat "$@"
EOF
cat > "$TMP/mock-bin/curl" <<'EOF'
#!/usr/bin/env bash
[ "${MOCK_CURL:-0}" = "1" ] || exec /usr/bin/curl "$@"
url="${!#}"
case "$url" in
  http://172.17.0.1:*/__stats) echo '{"send_calls":0}' ;;
  */healthz) echo '{"status":"ok"}' ;;
  */api/config) echo '{"mode":"pudge-real","network":"ckb_testnet","assets":["ckb"]}' ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$TMP/mock-bin/docker" "$TMP/mock-bin/uname" "$TMP/mock-bin/stat" "$TMP/mock-bin/curl"

step "A. Fail-closed remote tag check + staged/publish manifest verification (loopback OCI registry)"
bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "${LOCAL_IMAGE}:v9.9.9" >/dev/null
ok "absent remote tag confirmed via real imagetools inspect"
expect_fail "existing remote version tag rejected" bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "${LOCAL_IMAGE}:v0.1.10"

FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "$LOCAL_IMAGE" --tag v0.1.10 --digest "$DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet \
  --evidence-out "$TMP/evidence.json" >/dev/null
python3 -c 'import json,sys; e=json.load(open(sys.argv[1])); assert [p["platform"] for p in e["platforms"]] == ["linux/amd64"]; assert len(e["attestations"]) == 1; assert e["latest_digest"] is None' "$TMP/evidence.json"
ok "published index passes for linux/amd64 with its attestation and untouched :latest"

expect_fail "published manifest with wrong source revision rejected" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "127.0.0.1:${REG_PORT}/ckb-faucet-bad-rev" --tag v0.1.10 --digest "$BAD_REV_DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --evidence-out "$TMP/evidence-bad.json"
grep -q "label org.opencontainers.image.revision" "$TMP/last.log"
expect_fail "published index missing linux/amd64 rejected" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "127.0.0.1:${REG_PORT}/ckb-faucet-arm" --tag v0.1.10 --digest "$ARM_ONLY_DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --evidence-out "$TMP/evidence-arm.json"
grep -q "expected exactly one linux/amd64 image manifest" "$TMP/last.log"
expect_fail "published index with both amd64 and arm64 rejected" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "$EXISTING_IMAGE" --tag v0.1.10 --digest "$EXISTING_DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --evidence-out "$TMP/evidence-dual.json"
grep -q "expected exactly one linux/amd64 image manifest" "$TMP/last.log"
expect_fail "published manifest rejected when :latest moved to v0.1.10" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "$MOVED_IMAGE" --tag v0.1.10 --digest "$DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --evidence-out "$TMP/evidence-moved.json"

step "A2. Immutable stage -> verify -> promote binding (no official tag write on failure)"
expect_fail "stage phase refuses when official v0.1.10 tag already exists" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase stage --image "$LOCAL_IMAGE" --tag v0.1.10 --digest "$DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --evidence-out "$TMP/stage-early.json"

# Mirror CI: stage verification produces the immutable stage evidence BEFORE
# runtime checks and promotion; promote-ghcr-release.sh must bind to that
# input evidence without overwriting it.
FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase stage --image "$PROMOTE_IMAGE" --tag v0.1.10 --digest "$DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet \
  --evidence-out "$TMP/stage-promote.json" >/dev/null
STAGE_PROMOTE_BEFORE="$(shasum -a 256 "$TMP/stage-promote.json" | awk '{print $1}')"
FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$PROMOTE_IMAGE" --tag v0.1.10 --digest "$DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/stage-promote.json" --evidence-out "$TMP/publish-promote.json" >/dev/null 2>&1
[ "$(shasum -a 256 "$TMP/stage-promote.json" | awk '{print $1}')" = "$STAGE_PROMOTE_BEFORE" ] \
  || { echo "FAIL: promote-ghcr-release.sh overwrote input stage evidence" >&2; exit 1; }
python3 - "$TMP/stage-promote.json" "$TMP/publish-promote.json" <<'EOF'
import json, sys
s, p = map(lambda f: json.load(open(f)), sys.argv[1:3])
assert s["digest"] == p["digest"]
for a, b in zip(s["platforms"], p["platforms"]):
    for k in ("manifest_digest", "config_digest", "layer_digests"):
        assert a[k] == b[k], (k, a, b)
EOF
ok "promotion binds published v0.1.10 and sha tag to exact staged index/manifest/config digests"

: > "$TMP/registry-puts.log"
expect_fail "tampered amd64 staged artifact fails pre-check before official tag write" env FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$TAMPERED_IMAGE" --tag v0.1.10 --digest "$BAD_REV_DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/stage-tampered.json" --evidence-out "$TMP/publish-tampered.json"
grep -q "label org.opencontainers.image.revision" "$TMP/last.log"
bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "${TAMPERED_IMAGE}:v0.1.10" >/dev/null
! grep -q "/v2/ckb-faucet-tampered/manifests/v0.1.10" "$TMP/registry-puts.log" \
  || { echo "FAIL: official tag was written despite failed pre-check" >&2; exit 1; }
ok "failed pre-check left official v0.1.10 unwritten (registry PUT log clean)"

expect_fail "promotion refuses to overwrite an already-existing v0.1.10 tag" env FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$EXISTING_IMAGE" --tag v0.1.10 --digest "$DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/stage-existing.json" --evidence-out "$TMP/publish-existing.json"
[ "$(docker buildx imagetools inspect --raw "${EXISTING_IMAGE}:v0.1.10" | shasum -a 256 | awk '{print $1}')" = "${EXISTING_DIGEST#sha256:}" ] \
  || { echo "FAIL: pre-existing v0.1.10 tag was modified" >&2; exit 1; }
ok "existing v0.1.10 tag digest remained untouched on refused promotion"

python3 - "$TMP/stage-promote.json" "$TMP/stage-mismatch.json" <<'EOF'
import json, sys
s = json.load(open(sys.argv[1]))
s["platforms"][0]["config_digest"] = "sha256:" + "0" * 64
json.dump(s, open(sys.argv[2], "w"))
EOF
expect_fail "publish phase rejects per-platform config digest mismatch vs stage evidence" env FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase publish --image "$PROMOTE_IMAGE" --tag v0.1.10 --digest "$DIGEST" --version v0.1.10 \
  --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet \
  --stage-evidence "$TMP/stage-mismatch.json" --evidence-out "$TMP/publish-mismatch.json"

# Promotion must reject missing/stale input stage evidence BEFORE imagetools create.
: > "$TMP/registry-puts.log"
expect_fail "promotion rejects missing input stage evidence before official tag write" env FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$PROMOTE_FRESH_IMAGE" --tag v0.1.10 --digest "$DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/nonexistent-stage.json" --evidence-out "$TMP/publish-missing.json"
python3 - "$TMP/stage-promote.json" "$TMP/stage-stale.json" "$TMP/stage-truncated.json" <<'EOF'
import json, sys
s = json.load(open(sys.argv[1]))
stale = dict(s)
stale["platforms"] = [dict(p) for p in s["platforms"]]
stale["platforms"][0]["layer_digests"] = ["sha256:" + "0" * 64]
json.dump(stale, open(sys.argv[2], "w"))
truncated = dict(s)
truncated["platforms"] = []
json.dump(truncated, open(sys.argv[3], "w"))
EOF
expect_fail "promotion rejects stale input stage evidence before official tag write" env FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$PROMOTE_FRESH_IMAGE" --tag v0.1.10 --digest "$DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/stage-stale.json" --evidence-out "$TMP/publish-stale.json"
expect_fail "promotion rejects truncated input stage evidence before official tag write" env FAUCET_REGISTRY_INSECURE_LOCAL=1 bash "$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh" \
  --image "$PROMOTE_FRESH_IMAGE" --tag v0.1.10 --digest "$DIGEST" --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --short-sha aaaaaaa \
  --stage-evidence "$TMP/stage-truncated.json" --evidence-out "$TMP/publish-truncated.json"
bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "${PROMOTE_FRESH_IMAGE}:v0.1.10" >/dev/null
! grep -q "/v2/ckb-faucet-promote-fresh/manifests/v0.1.10" "$TMP/registry-puts.log" \
  || { echo "FAIL: official tag written despite missing/stale/truncated stage evidence" >&2; exit 1; }
ok "missing/stale/truncated stage evidence rejected before promotion (PUT log clean)"

# Runtime pre-check failure (mock bare start exits 0) must abort before promotion.
# Pre-generate stage-rt.json so a hypothetical promotion attempt would NOT
# fail on missing stage evidence; also run a MOCK_BARE_EXIT=1 negative control.
FAUCET_REGISTRY_INSECURE_LOCAL=1 python3 "$REPO_ROOT/faucet/scripts/verify_ghcr_manifest.py" \
  --phase stage --image "127.0.0.1:${REG_PORT}/ckb-faucet-runtime-fail" --tag v0.1.10 --digest "$DIGEST" \
  --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet \
  --evidence-out "$TMP/stage-rt.json" >/dev/null
env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" MOCK_BARE_EXIT=1 \
  bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z >/dev/null
ok "negative control: non-zero bare startup passes candidate pre-check"
: > "$TMP/registry-puts.log"
expect_fail "runtime pre-check failure aborts before official tag promotion" env PATH="$TMP/mock-bin:$PATH" MOCK_DOCKER_LOG="$TMP/rt-docker.log" bash -c "
  set -e
  MOCK_LABELS_JSON='$GOOD_LABELS' MOCK_BARE_EXIT=0 \
    bash '$REPO_ROOT/faucet/scripts/verify-release-image.sh' --image img --version v0.1.10 --revision '$REV' \
      --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z
  FAUCET_REGISTRY_INSECURE_LOCAL=1 bash '$REPO_ROOT/faucet/scripts/promote-ghcr-release.sh' \
    --image '127.0.0.1:${REG_PORT}/ckb-faucet-runtime-fail' --tag v0.1.10 --digest '$DIGEST' --revision '$REV' \
    --source https://github.com/ckb-devrel/ckb-faucet --stage-evidence '$TMP/stage-rt.json' --evidence-out '$TMP/pub-rt.json'
"
grep -q "bare-run" "$TMP/rt-docker.log" \
  || { echo "FAIL: runtime pre-check did not reach bare-start check" >&2; exit 1; }
bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "127.0.0.1:${REG_PORT}/ckb-faucet-runtime-fail:v0.1.10" >/dev/null
! grep -q "/v2/ckb-faucet-runtime-fail/manifests/v0.1.10" "$TMP/registry-puts.log" \
  || { echo "FAIL: official tag was written after runtime pre-check failure" >&2; exit 1; }
ok "failed runtime pre-check left official v0.1.10 unwritten (registry PUT log clean)"

# Cross-origin 307 redirect must strip the registry Authorization header.
python3 - "$REPO_ROOT/faucet/scripts" <<'EOF'
import importlib.util, sys, threading
from http.server import BaseHTTPRequestHandler, HTTPServer
spec = importlib.util.spec_from_file_location("vghcr", sys.argv[1] + "/verify_ghcr_manifest.py")
mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
seen = []
class Target(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        seen.append(self.headers.get("Authorization"))
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(b'{"token":"ok"}')
t = HTTPServer(("127.0.0.1", 0), Target)
threading.Thread(target=t.serve_forever, daemon=True).start()
class Redirect(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        self.send_response(307); self.send_header("Location", f"http://127.0.0.1:{t.server_address[1]}/sas"); self.end_headers()
r = HTTPServer(("127.0.0.1", 0), Redirect)
threading.Thread(target=r.serve_forever, daemon=True).start()
req = mod.urllib.request.Request(f"http://127.0.0.1:{r.server_address[1]}/token", headers={"Authorization": "Bearer secret"})
assert mod.OPENER.open(req).status == 200
r.shutdown(); t.shutdown()
assert seen == [None], f"Authorization leaked across origin: {seen}"
EOF
ok "cross-origin 307 redirect strips registry Authorization header"

for mode in "403 Forbidden" "401 Unauthorized" "dial tcp: i/o timeout"; do
  expect_fail "unreliable absence check ($mode) fails closed" env PATH="$TMP/mock-bin:$PATH" MOCK_TAG_MODE="$mode" bash "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "ghcr.io/ckb-devrel/ckb-faucet:v0.1.10"
done

step "B. Source/Cargo/entry gate tests (isolated git repo)"
git init -q --bare "$TMP/remote.git"
git clone -q "$TMP/remote.git" "$TMP/repo" 2>/dev/null
mkdir -p "$TMP/repo/faucet/scripts" "$TMP/repo/faucet/src"
printf '// test\n' > "$TMP/repo/faucet/src/lib.rs"
cp "$REPO_ROOT/faucet/scripts/verify-release-gate.sh" "$REPO_ROOT/faucet/scripts/check-ghcr-tag-absent.sh" "$REPO_ROOT/faucet/scripts/publish-ghcr.sh" "$TMP/repo/faucet/scripts/"
printf '[package]\nname = "faucet"\nversion = "0.1.10"\nedition = "2021"\n' > "$TMP/repo/faucet/Cargo.toml"
git -C "$TMP/repo" -c user.name=Test -c user.email=test@example.com add .
git -C "$TMP/repo" -c user.name=Test -c user.email=test@example.com commit -qm "init"
git -C "$TMP/repo" branch -M main
git -C "$TMP/repo" push -qu origin main
git -C "$TMP/repo" tag -a v0.1.10 -m "release v0.1.10"
git -C "$TMP/repo" push -q origin v0.1.10
MAIN_SHA="$(git -C "$TMP/repo" rev-parse HEAD)"
REMOTE_TAG_REF="refs/faucet-release-gate/tags/v0.1.10"
# Mirror CI: fetch the real remote tag object into an isolated ref.
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"

# Empty registry: every manifest returns 404 MANIFEST_UNKNOWN.
cat > "$TMP/empty_registry.py" <<'EOF'
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self): self.send_response(404); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}')
    def do_HEAD(self): self.send_response(404); self.end_headers()
srv = HTTPServer(("127.0.0.1", 0), H)
open(sys.argv[1], "w").write(str(srv.server_address[1]))
srv.serve_forever()
EOF
python3 "$TMP/empty_registry.py" "$TMP/empty.port" &
PIDS+=("$!")
for _ in $(seq 1 40); do [ -s "$TMP/empty.port" ] && break; sleep 0.1; done
EMPTY_IMAGE="127.0.0.1:$(cat "$TMP/empty.port")/ckb-faucet"

# Reproduce run 49084964243: actions/checkout wrote the dereferenced commit
# into the runner-local refs/tags/v0.1.10 instead of the annotated tag object.
git -C "$TMP/repo" update-ref refs/tags/v0.1.10 "$MAIN_SHA"
[ "$(git -C "$TMP/repo" cat-file -t refs/tags/v0.1.10)" = "commit" ] \
  || { echo "FAIL: checkout reproduction did not produce a commit-typed local tag" >&2; exit 1; }
expect_fail "checkout-rewritten runner-local tag ref rejected without isolated remote tag ref" env PATH="$TMP/mock-bin:$PATH" FAUCET_GHCR_IMAGE="$EMPTY_IMAGE" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" \
  --event push --tag v0.1.10 --main-ref origin/main --expected-sha "$MAIN_SHA" --require-annotated-tag --check-remote

FAUCET_GHCR_IMAGE="$EMPTY_IMAGE" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" \
  --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --expected-sha "$MAIN_SHA" \
  --require-annotated-tag --check-remote >/dev/null
ok "checkout-clobbered local tag passes when verified against real remote tag object ($REMOTE_TAG_REF)"

expect_fail "gate rejects retired v0.1.9 tag" env PATH="$TMP/mock-bin:$PATH" FAUCET_GHCR_IMAGE="$EMPTY_IMAGE" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.9 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
expect_fail "existing same-name remote version rejected by gate" env PATH="$TMP/mock-bin:$PATH" MOCK_TAG_MODE=exists bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
expect_fail "gate rejects workflow_dispatch event" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event workflow_dispatch --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
expect_fail "gate rejects faucet-v0.1.10 tag" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag faucet-v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
expect_fail "gate rejects prerelease v0.1.10-rc.1" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10-rc.1 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
expect_fail "gate rejects push with --allow-dirty" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --allow-dirty --require-annotated-tag --check-remote
expect_fail "gate rejects non-tag tag-ref" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "refs/heads/main" --main-ref origin/main --require-annotated-tag --check-remote

echo "dirty" >> "$TMP/repo/faucet/Cargo.toml"
expect_fail "dirty working tree rejected" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
git -C "$TMP/repo" checkout -q -- faucet/Cargo.toml

git -C "$TMP/repo" checkout -qb side
echo "side" > "$TMP/repo/side.txt"
git -C "$TMP/repo" add side.txt
git -C "$TMP/repo" -c user.name=Test -c user.email=test@example.com commit -qm "side commit"
git -C "$TMP/repo" tag -f -a v0.1.10 -m "side" >/dev/null
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
expect_fail "tag commit not on origin/main rejected" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote
git -C "$TMP/repo" checkout -q main
git -C "$TMP/repo" tag -d v0.1.10 >/dev/null
git -C "$TMP/repo" tag v0.1.10
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
expect_fail "lightweight remote tag rejected when annotated tag required" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --require-annotated-tag --check-remote

# Annotated tag whose target object is a blob (not a commit) must fail closed.
BLOB_SHA="$(printf 'not a commit' | git -C "$TMP/repo" hash-object -w --stdin)"
git -C "$TMP/repo" tag -a v0.1.10-blob -m "blob target" "$BLOB_SHA"
git -C "$TMP/repo" push -qf origin "refs/tags/v0.1.10-blob:refs/tags/v0.1.10"
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
expect_fail "annotated tag pointing to a blob (non-commit target) rejected" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --expected-sha "$MAIN_SHA" --require-annotated-tag --check-remote

# Annotated tag on a different commit on main (HEAD/event SHA mismatch) rejected.
git -C "$TMP/repo" checkout -qb next-main
echo "next" > "$TMP/repo/next.txt"
git -C "$TMP/repo" add next.txt
git -C "$TMP/repo" -c user.name=Test -c user.email=test@example.com commit -qm "next on main"
git -C "$TMP/repo" push -q origin next-main:main
git -C "$TMP/repo" fetch -q origin "+refs/heads/main:refs/remotes/origin/main"
NEXT_SHA="$(git -C "$TMP/repo" rev-parse origin/main)"
git -C "$TMP/repo" tag -f -a v0.1.10 -m "next" "$NEXT_SHA"
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
git -C "$TMP/repo" checkout -q main
expect_fail "remote tag dereferencing to a different commit than HEAD/event SHA rejected" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --expected-sha "$MAIN_SHA" --require-annotated-tag --check-remote

git -C "$TMP/repo" push -qf origin "$MAIN_SHA:refs/heads/main"
git -C "$TMP/repo" fetch -q origin "+refs/heads/main:refs/remotes/origin/main"
git -C "$TMP/repo" tag -f -a v0.1.10 -m "release v0.1.10" "$MAIN_SHA"
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
expect_fail "event SHA mismatch rejected even when HEAD matches remote tag commit" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --expected-sha "$NEXT_SHA" --require-annotated-tag --check-remote

printf '[package]\nname = "faucet"\nversion = "0.1.11"\nedition = "2021"\n' > "$TMP/repo/faucet/Cargo.toml"
git -C "$TMP/repo" add faucet/Cargo.toml
git -C "$TMP/repo" -c user.name=Test -c user.email=test@example.com commit -qm "bump"
BUMP_SHA="$(git -C "$TMP/repo" rev-parse HEAD)"
git -C "$TMP/repo" tag -f -a v0.1.10 -m "bump" "$BUMP_SHA"
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" fetch --no-tags -q origin "+refs/tags/v0.1.10:${REMOTE_TAG_REF}"
expect_fail "Cargo version mismatch (0.1.11 vs v0.1.10) rejected with HEAD matching tag commit" env PATH="$TMP/mock-bin:$PATH" bash "$TMP/repo/faucet/scripts/verify-release-gate.sh" --event push --tag v0.1.10 --tag-ref "$REMOTE_TAG_REF" --main-ref origin/main --expected-sha "$BUMP_SHA" --require-annotated-tag --check-remote
git -C "$TMP/repo" reset -q --hard HEAD~1
git -C "$TMP/repo" tag -f -a v0.1.10 -m "release v0.1.10" "$MAIN_SHA"
git -C "$TMP/repo" push -qf origin v0.1.10
git -C "$TMP/repo" push -qf origin main

step "C. Candidate image verification + local push/latest bypass rejection"
env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" \
  --image img --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z >/dev/null
ok "candidate image passes OCI + real-only + fail-closed startup checks"
STAGED_REF="ghcr.io/ckb-devrel/ckb-faucet@sha256:$(printf '1%.0s' $(seq 1 64))"
env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" MOCK_REPO_DIGESTS="[\"$STAGED_REF\"]" bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" \
  --image "$STAGED_REF" --expected-repo-digest "$STAGED_REF" --version v0.1.10 --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z >/dev/null
ok "candidate runtime check binds to the exact staged manifest digest"
expect_fail "candidate runtime check rejects unpulled/mismatched repo digest" env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" MOCK_REPO_DIGESTS='[]' bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" \
  --image "$STAGED_REF" --expected-repo-digest "$STAGED_REF" --version v0.1.10 --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z

BAD_LABELS="$(echo "$GOOD_LABELS" | sed "s/$REV/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/")"
expect_fail "candidate image with mismatched revision label rejected" env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$BAD_LABELS" bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z
UNKNOWN_LABELS="$(echo "$GOOD_LABELS" | sed 's/2026-12-13T05:00:00Z/unknown/')"
expect_fail "candidate image with unknown created label rejected" env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$UNKNOWN_LABELS" bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --created unknown
expect_fail "candidate image exposing mock help rejected" env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" MOCK_HELP_TEXT="real Pudge --mock-seed" bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z
expect_fail "candidate image with zero-exit bare startup rejected" env PATH="$TMP/mock-bin:$PATH" MOCK_LABELS_JSON="$GOOD_LABELS" MOCK_BARE_EXIT=0 bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z
cat > "$TMP/mock-stub" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = "--gen-synthetic-keys" ]; then
  mkdir -p "$2"
  echo '{}' > "$2/ckb-hot.json"; echo '{}' > "$2/cwbtc-hot.json"
  chmod 600 "$2/ckb-hot.json" "$2/cwbtc-hot.json"
  echo "ckt1mocka"; echo "ckt1mockb"
  exit 0
fi
sleep 30
EOF
chmod +x "$TMP/mock-stub"
env PATH="$TMP/mock-bin:$PATH" MOCK_UNAME=Linux MOCK_CURL=1 MOCK_DOCKER_LOG="$TMP/linux-docker.log" MOCK_LABELS_JSON="$GOOD_LABELS" \
  bash "$REPO_ROOT/faucet/scripts/verify-release-image.sh" --image img --version v0.1.10 --revision "$REV" \
  --source https://github.com/ckb-devrel/ckb-faucet --created 2026-12-13T05:00:00Z --stub-bin "$TMP/mock-stub" >/dev/null
grep -q -- "--user $(id -u):$(id -g)" "$TMP/linux-docker.log" \
  || { echo "FAIL: Linux smoke container missing host uid:gid override" >&2; exit 1; }
ok "Linux-equivalent startup smoke passes (GNU stat, docker0 gateway probe, host uid:gid secret read)"
expect_fail "publish-ghcr.sh --push rejected" bash "$REPO_ROOT/faucet/scripts/publish-ghcr.sh" --version v0.1.10 --push
expect_fail "publish-ghcr.sh --force-retag rejected" bash "$REPO_ROOT/faucet/scripts/publish-ghcr.sh" --version v0.1.10 --force-retag
expect_fail "publish-ghcr.sh --no-latest rejected" bash "$REPO_ROOT/faucet/scripts/publish-ghcr.sh" --version v0.1.10 --no-latest
expect_fail "publish-ghcr.sh retired v0.1.9 version rejected" bash "$REPO_ROOT/faucet/scripts/publish-ghcr.sh" --version v0.1.9

step "D. Static workflow invariants"
python3 - "$REPO_ROOT/.github/workflows/faucet-release.yml" <<'EOF'
import re, sys
text = open(sys.argv[1]).read()
try:
    import yaml
    doc = yaml.safe_load(text)
    triggers = doc.get("on", doc.get(True))
    assert triggers["push"]["tags"] == ["v0.1.10"], triggers
    assert "workflow_dispatch" not in triggers, triggers
    assert doc["concurrency"]["cancel-in-progress"] is False, doc["concurrency"]
    jobs = doc["jobs"]
    assert set(jobs) == {"test", "gate", "publish"}, jobs.keys()
    assert doc.get("permissions") == {"contents": "read"}, doc.get("permissions")
    assert jobs["test"]["permissions"] == {"contents": "read"}, jobs["test"]["permissions"]
    assert jobs["gate"]["permissions"] == {"contents": "read", "packages": "read"}, jobs["gate"]["permissions"]
    assert jobs["publish"]["permissions"] == {"contents": "read", "packages": "write"}, jobs["publish"]["permissions"]
    assert "packages" not in jobs["test"]["permissions"]
    assert "write" not in jobs["gate"]["permissions"].values()
    gate_names = [s["name"] for s in jobs["gate"]["steps"]]
    assert any("Enforce release gate" in n for n in gate_names), gate_names
    publish_steps = jobs["publish"]["steps"]
    names = [s["name"] for s in publish_steps]
    def find_idx(sub):
        return next(i for i, n in enumerate(names) if sub in n)
    stage_idx = find_idx("Build linux/amd64 artifact and push by immutable digest only")
    verify_stage_idx = find_idx("Verify staged immutable linux/amd64 manifest")
    runtime_idx = find_idx("Verify runtime of the exact staged")
    promote_idx = find_idx("Promote verified immutable digest")
    assert stage_idx < verify_stage_idx < runtime_idx < promote_idx, names
    build_step = publish_steps[stage_idx]
    assert build_step["uses"].startswith("docker/build-push-action@"), build_step
    build_inputs = build_step["with"]
    expected_output = "type=image,name=${{ needs.gate.outputs.image }},push=true,push-by-digest=true"
    assert build_inputs["outputs"] == expected_output, build_inputs
    assert "tags" not in build_inputs and not build_inputs.get("push"), build_inputs
    assert build_inputs["platforms"] == "linux/amd64", build_inputs
    assert build_inputs["cache-from"] == "type=gha,scope=faucet-release-amd64", build_inputs
    assert build_inputs["provenance"] is True and build_inputs["sbom"] is True, build_inputs
    gate_steps = jobs["gate"]["steps"]
    gate_fetch = next(s for s in gate_steps if "Fetch latest default branch" in s["name"])
    assert "+refs/tags/${RELEASE_TAG}:refs/faucet-release-gate/tags/${RELEASE_TAG}" in gate_fetch["run"], gate_fetch["run"]
    assert gate_fetch["run"].index("+refs/tags/") < gate_fetch["run"].index("unset-all"), gate_fetch["run"]
    gate_step = next(s for s in gate_steps if "Enforce release gate" in s["name"])
    assert "--tag-ref \"$REMOTE_TAG_REF\"" in gate_step["run"], gate_step["run"]
    assert gate_step["env"]["REMOTE_TAG_REF"] == "refs/faucet-release-gate/tags/${{ github.ref_name }}"
    reval_idx = find_idx("Re-validate release entry")
    reval_run = publish_steps[reval_idx]["run"]
    assert "+refs/tags/${RELEASE_TAG}:${REMOTE_TAG_REF}" in reval_run, reval_run
    assert reval_run.index("+refs/tags/") < reval_run.index("unset-all"), reval_run
    assert "--tag-ref \"$REMOTE_TAG_REF\"" in reval_run, reval_run
    for required in ("Re-validate release entry", "Confirm official version tag is absent"):
        assert any(required in n for n in names[:stage_idx]), f"missing pre-stage step: {required}"
    login_idx = next(i for i, s in enumerate(publish_steps) if s.get("uses", "").startswith("docker/login-action"))
    assert "--check-remote" in publish_steps[reval_idx]["run"], publish_steps[reval_idx]["run"]
    assert login_idx < reval_idx < stage_idx, "GHCR login must precede remote tag re-validation and staging"
    build_steps = [s for s in publish_steps if s.get("uses", "").startswith("docker/build-push-action@")]
    ops_idx = find_idx("Stage maintenance image")
    ops_verify_idx = find_idx("Verify and promote the staged maintenance image")
    assert runtime_idx < ops_idx < ops_verify_idx < promote_idx, names
    assert build_steps == [build_step, publish_steps[ops_idx]], build_steps
    ops = publish_steps[ops_idx]["with"]
    assert ops["file"] == "faucet/Dockerfile.ops"
    assert ops["outputs"] == expected_output.replace("}},push", "}}-ops,push")
    assert "tags" not in ops and not ops.get("push")
    assert ops["platforms"] == "linux/amd64" and ops["provenance"] and ops["sbom"]
    assert "${IMAGE}-ops:" in publish_steps[find_idx("Confirm official version tag is absent")]["run"]
    ops_run = publish_steps[ops_verify_idx]["run"]
    assert ops_run.index("verify_ghcr_manifest.py") < ops_run.index("verify-ops-image.sh") < ops_run.index("promote-ghcr-release.sh")
except ImportError:
    assert not re.search(r"^\s+workflow_dispatch:", text, re.M)
    assert '"v0.1.10"' in text and "cancel-in-progress: false" in text
    assert not re.search(r"type=raw,value=latest", text)
    print("SKIP: full workflow YAML assertions require PyYAML; basic text checks passed", file=sys.stderr)
else:
    print("Workflow static invariants OK")
EOF
ok "workflow static checks completed (full YAML assertions require PyYAML)"

echo
echo "ALL $PASS_COUNT synthetic release-gate checks PASSED"
