#!/usr/bin/env python3
"""Post-push verification and evidence capture for the official GHCR release.

Verifies that the pushed manifest index digest matches the build output,
contains both linux/amd64 and linux/arm64 image manifests, resolves the
release tag to the same digest, and fetches each platform's OCI image config
blob from the registry to confirm version/revision/source/created labels
match the locally verified candidate. Never moves or deletes tags.

Usage:
  GHCR_USER=<user> GHCR_TOKEN=<token> python3 faucet/scripts/verify_ghcr_manifest.py \
    --image ghcr.io/owner/ckb-faucet --tag v0.1.0 --digest sha256:... \
    --version v0.1.0 --revision <40-char-sha> --source https://github.com/owner/repo \
    --evidence-out release-evidence.json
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
            raise SystemExit(f"FAIL: published {labels} label {key}={got!r} != {want!r}")
    created = labels.get("org.opencontainers.image.created", "")
    if not ISO_UTC.match(created):
        raise SystemExit(f"FAIL: published OCI created label {created!r} is not ISO-8601 UTC")
    if not labels.get("org.opencontainers.image.title"):
        raise SystemExit("FAIL: published OCI title label is missing")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--digest", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--source", required=True)
    parser.add_argument("--evidence-out", required=True)
    args = parser.parse_args()

    args.image = args.image.lower()
    if args.tag != "v0.1.0" or args.version != "v0.1.0":
        raise SystemExit("FAIL: only canonical v0.1.0 release is allowed")
    if not re.match(r"^[0-9a-f]{40}$", args.revision):
        raise SystemExit("FAIL: --revision must be a full 40-char lowercase git SHA")
    if not re.match(r"^sha256:[0-9a-f]{64}$", args.digest):
        raise SystemExit("FAIL: --digest must be a sha256 digest")
    if not args.source.startswith("https://"):
        raise SystemExit("FAIL: --source must be https://")
    if "/" not in args.image:
        raise SystemExit("FAIL: --image must be <registry>/<repo>")
    registry, repo = args.image.split("/", 1)

    raw_index = imagetools_raw(f"{args.image}@{args.digest}")
    got_digest = f"sha256:{hashlib.sha256(raw_index).hexdigest()}"
    if got_digest != args.digest:
        raise SystemExit(f"FAIL: registry index digest {got_digest} != build digest {args.digest}")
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
        raise SystemExit(f"FAIL: published manifest is missing required platforms: {missing}")

    token = registry_token(registry, repo)
    platform_evidence = []
    label_sets = []
    for key in ("linux/amd64", "linux/arm64"):
        plat_digest = platforms[key]
        raw_manifest = json.loads(imagetools_raw(f"{args.image}@{plat_digest}"))
        config_digest = (raw_manifest.get("config") or {}).get("digest")
        if not config_digest:
            raise SystemExit(f"FAIL: platform manifest {plat_digest} has no config digest")
        labels = fetch_config_labels(registry, repo, config_digest, token)
        check_labels(labels, args)
        label_sets.append(labels)
        platform_evidence.append({"platform": key, "manifest_digest": plat_digest, "config_digest": config_digest, "labels": labels})

    if label_sets[0] != label_sets[1]:
        raise SystemExit("FAIL: OCI labels differ between linux/amd64 and linux/arm64")

    tag_raw = imagetools_raw(f"{args.image}:{args.tag}")
    tag_digest = f"sha256:{hashlib.sha256(tag_raw).hexdigest()}"
    if tag_digest != args.digest:
        raise SystemExit(f"FAIL: tag {args.tag} resolves to {tag_digest}, expected {args.digest}")

    latest_digest = None
    try:
        latest_raw = imagetools_raw(f"{args.image}:latest", allow_missing=True)
        latest_digest = f"sha256:{hashlib.sha256(latest_raw).hexdigest()}"
    except ImageNotFound:
        latest_digest = None
    if latest_digest == args.digest:
        raise SystemExit("FAIL: :latest points to the v0.1.0 first-release digest; first release must not move :latest")

    evidence = {
        "image": args.image,
        "tag": args.tag,
        "digest": args.digest,
        "immutable_ref": f"{args.image}@{args.digest}",
        "revision": args.revision,
        "source": args.source,
        "platforms": platform_evidence,
        "attestations": attestations,
        "latest_digest_after_push": latest_digest,
        "checks": [
            "index_digest_matches_build",
            "linux_amd64_and_linux_arm64_present",
            "oci_config_labels_match_candidate",
            "tag_resolves_to_digest",
            "latest_not_moved_to_v0_1_0",
        ],
        "verified_at": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    }
    with open(args.evidence_out, "w", encoding="utf-8") as fh:
        json.dump(evidence, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print(f"PASS: published {evidence['immutable_ref']} verified for linux/amd64 + linux/arm64")
    print(f"Evidence written to {args.evidence_out}")


if __name__ == "__main__":
    main()
