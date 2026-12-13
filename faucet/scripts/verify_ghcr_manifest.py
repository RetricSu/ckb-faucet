#!/usr/bin/env python3
"""Two-phase immutable artifact verification and evidence capture for GHCR.

Phase ``stage`` (after digest-only push, before the v0.1.1 tag is written):
  * Verifies the registry index digest equals the build digest.
  * Requires linux/amd64 and linux/arm64 image manifests.
  * Fetches each platform's OCI config blob and asserts version/revision/
    source/created labels match the release coordinates.
  * Asserts the official release tag (v0.1.1) does NOT exist yet.
  * Records per-platform manifest, config and layer digests to --evidence-out.

Phase ``publish`` (after promoting the verified digest to v0.1.1):
  * Asserts v0.1.1 resolves to the exact verified index digest.
  * Re-verifies the index, platforms and OCI config labels.
  * If --stage-evidence is given, asserts every platform's manifest_digest,
    config_digest and layer digests are identical to the pre-promotion stage.
  * Asserts :latest does not point to the v0.1.1 digest.

Usage:
  GHCR_USER=<user> GHCR_TOKEN=<token> python3 faucet/scripts/verify_ghcr_manifest.py \
    --phase stage --image ghcr.io/owner/ckb-faucet --tag v0.1.1 --digest sha256:... \
    --version v0.1.1 --revision <40-char-sha> --source https://github.com/owner/repo \
    --evidence-out stage-evidence.json
"""
import argparse
import base64
import datetime as dt
import hashlib
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Optional

ISO_UTC = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
SHA256_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
NOT_FOUND = re.compile(r"(: not found|manifest unknown|MANIFEST_UNKNOWN)", re.I)


class ImageNotFound(Exception):
    pass


class StripAuthRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Do not forward the registry Bearer token to cross-origin SAS redirects."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None:
            if urllib.parse.urlsplit(req.full_url).netloc != urllib.parse.urlsplit(newurl).netloc:
                new_req.remove_header("Authorization")
        return new_req


OPENER = urllib.request.build_opener(StripAuthRedirectHandler)


def imagetools_raw(ref: str, allow_missing: bool = False) -> bytes:
    proc = subprocess.run(
        ["docker", "buildx", "imagetools", "inspect", "--raw", ref],
        capture_output=True,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode(errors="replace")
        if allow_missing and NOT_FOUND.search(err):
            raise ImageNotFound(ref)
        raise SystemExit(f"FAIL: imagetools inspect --raw {ref} failed:\n{err}")
    return proc.stdout


def resolve_tag_digest(image: str, tag: str) -> Optional[str]:
    try:
        raw = imagetools_raw(f"{image}:{tag}", allow_missing=True)
        return f"sha256:{hashlib.sha256(raw).hexdigest()}"
    except ImageNotFound:
        return None


def registry_scheme(registry: str) -> str:
    host = registry.split(":", 1)[0]
    if host in ("localhost", "127.0.0.1") and os.environ.get("FAUCET_REGISTRY_INSECURE_LOCAL") == "1":
        return "http"
    return "https"


def registry_token(registry: str, repo: str) -> Optional[str]:
    user = os.environ.get("GHCR_USER")
    token = os.environ.get("GHCR_TOKEN")
    query = urllib.parse.urlencode({"service": registry, "scope": f"repository:{repo}:pull"})
    url = f"{registry_scheme(registry)}://{registry}/token?{query}"
    headers = {}
    if user and token:
        basic = base64.b64encode(f"{user}:{token}".encode()).decode()
        headers["Authorization"] = f"Basic {basic}"
    req = urllib.request.Request(url, headers=headers)
    try:
        with OPENER.open(req, timeout=20) as resp:
            return json.load(resp)["token"]
    except urllib.error.HTTPError as exc:
        if user and token:
            raise SystemExit(f"FAIL: registry token request returned HTTP {exc.code} for {repo}")
        if exc.code == 404:
            return None  # unauthenticated local registry without a token endpoint
        return None
    except urllib.error.URLError as exc:
        raise SystemExit(f"FAIL: registry token request failed: {exc.reason}")


def fetch_config_labels(registry: str, repo: str, config_digest: str, token: Optional[str]) -> dict:
    headers = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(f"{registry_scheme(registry)}://{registry}/v2/{repo}/blobs/{config_digest}", headers=headers)
    try:
        with OPENER.open(req, timeout=20) as resp:
            return (json.load(resp).get("config") or {}).get("Labels") or {}
    except urllib.error.HTTPError as exc:
        raise SystemExit(f"FAIL: fetching config blob {config_digest} returned HTTP {exc.code}")


def check_labels(labels: dict, args) -> None:
    expected = {
        "org.opencontainers.image.version": args.version,
        "org.opencontainers.image.revision": args.revision,
        "org.opencontainers.image.source": args.source,
    }
    for key, want in expected.items():
        got = labels.get(key)
        if got != want:
            raise SystemExit(f"FAIL: {args.phase} {labels} label {key}={got!r} != {want!r}")
    created = labels.get("org.opencontainers.image.created", "")
    if not ISO_UTC.match(created):
        raise SystemExit(f"FAIL: {args.phase} OCI created label {created!r} is not ISO-8601 UTC")
    if not labels.get("org.opencontainers.image.title"):
        raise SystemExit(f"FAIL: {args.phase} OCI title label is missing")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--phase", choices=("stage", "publish"), required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--stage-evidence")
    parser.add_argument("--evidence-out", required=True)
    args = parser.parse_args()

    args.image = args.image.lower()
    if args.tag != "v0.1.1" or args.version != "v0.1.1":
        raise SystemExit("FAIL: only canonical v0.1.1 release is allowed")
    if not re.match(r"^[0-9a-f]{40}$", args.revision):
        raise SystemExit("FAIL: --revision must be a full 40-char lowercase git SHA")
    if not SHA256_RE.match(args.digest):
        raise SystemExit("FAIL: --digest must be a sha256 digest")
    if not args.source.startswith("https://"):
        raise SystemExit("FAIL: --source must be https://")
    if "/" not in args.image:
        raise SystemExit("FAIL: --image must be <registry>/<repo>")
    registry, repo = args.image.split("/", 1)

    if args.phase == "stage":
        existing = resolve_tag_digest(args.image, args.tag)
        if existing is not None:
            raise SystemExit(f"FAIL: official tag {args.image}:{args.tag} already exists ({existing}); refusing to overwrite")
    else:
        tag_digest = resolve_tag_digest(args.image, args.tag)
        if tag_digest is None:
            raise SystemExit(f"FAIL: official tag {args.image}:{args.tag} does not exist after promotion")
        if tag_digest != args.digest:
            raise SystemExit(f"FAIL: tag {args.tag} resolves to {tag_digest}, expected {args.digest}")

    raw_index = imagetools_raw(f"{args.image}@{args.digest}")
    got_digest = f"sha256:{hashlib.sha256(raw_index).hexdigest()}"
    if got_digest != args.digest:
        raise SystemExit(f"FAIL: registry index digest {got_digest} != expected {args.digest}")
    index = json.loads(raw_index)
    manifests = index.get("manifests") or []

    platforms = {}
    attestations = []
    for entry in manifests:
        plat = entry.get("platform") or {}
        annotations = entry.get("annotations") or {}
        if annotations.get("vnd.docker.reference.type") == "attestation-manifest":
            attestations.append({"platform": f"{plat.get('os')}/{plat.get('architecture')}", "digest": entry["digest"]})
            continue
        key = f"{plat.get('os')}/{plat.get('architecture')}"
        if key in ("linux/amd64", "linux/arm64"):
            if key in platforms:
                raise SystemExit(f"FAIL: duplicate manifest for {key}")
            platforms[key] = entry["digest"]

    missing = [p for p in ("linux/amd64", "linux/arm64") if p not in platforms]
    if missing:
        raise SystemExit(f"FAIL: {args.phase} manifest is missing required platforms: {missing}")

    token = registry_token(registry, repo)
    platform_evidence = []
    label_sets = []
    for key in ("linux/amd64", "linux/arm64"):
        plat_digest = platforms[key]
        raw_manifest = json.loads(imagetools_raw(f"{args.image}@{plat_digest}"))
        config_digest = (raw_manifest.get("config") or {}).get("digest")
        if not config_digest or not SHA256_RE.match(config_digest):
            raise SystemExit(f"FAIL: platform manifest {plat_digest} has an invalid config digest")
        layers = [layer["digest"] for layer in (raw_manifest.get("layers") or [])]
        labels = fetch_config_labels(registry, repo, config_digest, token)
        check_labels(labels, args)
        label_sets.append(labels)
        platform_evidence.append({
            "platform": key,
            "manifest_digest": plat_digest,
            "config_digest": config_digest,
            "layer_digests": layers,
            "labels": labels,
        })

    if label_sets[0] != label_sets[1]:
        raise SystemExit(f"FAIL: {args.phase} OCI labels differ between linux/amd64 and linux/arm64")

    if args.phase == "publish" and args.stage_evidence:
        stage = json.load(open(args.stage_evidence, encoding="utf-8"))
        if stage.get("digest") != args.digest or stage.get("revision") != args.revision:
            raise SystemExit("FAIL: stage evidence digest/revision does not match publish coordinates")
        stage_plats = {p["platform"]: p for p in stage.get("platforms", [])}
        for plat in platform_evidence:
            before = stage_plats.get(plat["platform"])
            if before is None:
                raise SystemExit(f"FAIL: platform {plat['platform']} missing from stage evidence")
            for field in ("manifest_digest", "config_digest", "layer_digests"):
                if before.get(field) != plat[field]:
                    raise SystemExit(
                        f"FAIL: {plat['platform']} {field} changed between stage ({before.get(field)}) and publish ({plat[field]})"
                    )

    latest_digest = resolve_tag_digest(args.image, "latest")
    if latest_digest == args.digest:
        raise SystemExit("FAIL: :latest points to the v0.1.1 first-release digest; first release must not move :latest")

    evidence = {
        "phase": args.phase,
        "image": args.image,
        "tag": args.tag,
        "digest": args.digest,
        "immutable_ref": f"{args.image}@{args.digest}",
        "revision": args.revision,
        "source": args.source,
        "platforms": platform_evidence,
        "attestations": attestations,
        "latest_digest": latest_digest,
        "checks": [
            "index_digest_matches_build",
            "linux_amd64_and_linux_arm64_present",
            "per_platform_manifest_config_layer_digests_recorded",
            "oci_config_labels_match_release",
            ("official_tag_absent_before_promotion" if args.phase == "stage" else "tag_resolves_to_staged_digest"),
            ("stage_digests_bound_to_publish" if args.phase == "publish" and args.stage_evidence else "stage_evidence_not_supplied"),
            "latest_not_moved_to_release_digest",
        ],
        "verified_at": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    }
    with open(args.evidence_out, "w", encoding="utf-8") as fh:
        json.dump(evidence, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"PASS [{args.phase}]: {evidence['immutable_ref']} verified for linux/amd64 + linux/arm64")
    for plat in platform_evidence:
        print(f"  {plat['platform']}: manifest={plat['manifest_digest']} config={plat['config_digest']}")
    print(f"Evidence written to {args.evidence_out}")


if __name__ == "__main__":
    main()
