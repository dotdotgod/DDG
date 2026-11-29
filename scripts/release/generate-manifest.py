#!/usr/bin/env python3
"""Generate the updater manifest and canonical SHA256SUMS from final release assets."""
import argparse
import base64
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[2]
HEADLESS = ("ddg", "ddg-agents-host", "ddg-terminal-server")
DESKTOP = (*HEADLESS, "ddg-agents-native")
MAC_CONTENTS = "DDG Agents.app/Contents/"
PLATFORMS = {
    "darwin-arm64": ("app.zip", MAC_CONTENTS + "MacOS/", "", DESKTOP),
    "darwin-x86_64": ("app.zip", MAC_CONTENTS + "MacOS/", "", DESKTOP),
    "linux-x86_64": ("tar.gz", "", "", HEADLESS),
    "linux-aarch64": ("tar.gz", "", "", HEADLESS),
    "windows-x86_64": ("zip", "", ".exe", DESKTOP),
}
NUMBER = r"(?:0|[1-9][0-9]*)"
PRE = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
TAG = re.compile(rf"v?({NUMBER}\.{NUMBER}\.{NUMBER})(-{PRE}(?:\.{PRE})*)?(\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?")


def sha256(stream):
    digest = hashlib.sha256()
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        digest.update(chunk)
    return digest.hexdigest()


def inspect_archive(path, platform, prefix, extension, binaries):
    with path.open("rb") as stream:
        digest = sha256(stream)
        size = stream.tell()
        stream.seek(0)
        is_tar = path.name.endswith(".tar.gz")
        archive = tarfile.open(fileobj=stream, mode="r:gz") if is_tar else zipfile.ZipFile(stream)
        with archive:
            members = {}
            for member in archive.getmembers() if is_tar else archive.infolist():
                name = member.name if is_tar else member.filename
                name = name.rstrip("/")
                if name in members or any(part == "__MACOSX" or part.startswith("._") for part in name.split("/")):
                    raise ValueError(f"{path.name}: duplicate or AppleDouble member {name!r}")
                members[name] = member

            def regular_file(name):
                member = members.get(name)
                if is_tar:
                    valid = member is not None and member.isfile()
                else:
                    valid = (member is not None and not member.is_dir()
                             and stat.S_IFMT(member.external_attr >> 16) in (0, stat.S_IFREG))
                if not valid:
                    raise ValueError(f"{path.name}: missing regular file {name!r}")
                return archive.extractfile(member) if is_tar else archive.open(member)

            notices = (MAC_CONTENTS + "Resources/" if prefix else "") + "THIRD_PARTY_NOTICES.txt"
            with regular_file(notices):
                pass
            hashes = {}
            for bin_name in binaries:
                name = prefix + bin_name + extension
                with regular_file(name) as binary:
                    hashes[bin_name] = {"path": name, "sha256": sha256(binary)}
    return {"platform": platform, "name": path.name, "sha256": digest, "size": size, "binaries": hashes}


def openssl(*args):
    return subprocess.check_output(["openssl", *args], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def ed25519_public(key_path):
    public = openssl("pkey", "-in", key_path, "-pubout", "-outform", "DER")
    if len(public) != 44 or not public.startswith(bytes.fromhex("302a300506032b6570032100")):
        raise ValueError("expected an Ed25519 PEM private key")
    return public


def detached_signature(payload_path, key_path, key_id):
    signature = openssl("pkeyutl", "-sign", "-rawin", "-inkey", key_path, "-in", payload_path)
    if len(signature) != 64:
        raise ValueError("expected a 64-byte Ed25519 signature")
    return json_bytes({"algorithm": "ed25519", "key_id": key_id, "value": base64.b64encode(signature).decode("ascii")})


def installer_hashes(outputs, version, channel):
    names = [f"ddg-agents-{version}-install.sh"]
    if channel == "stable":
        names += [f"ddg-agents-{version}-windows-x86_64.msi",
                  f"ddg-agents_{version}_amd64.deb", f"ddg-agents_{version}_arm64.deb"]
    candidates = {p.name: p for p in outputs.iterdir()
                  if re.fullmatch(r"ddg-agents[-_].*(?:\.msi|\.deb|[-_]install\.sh)", p.name, re.I)}
    if extra := sorted(candidates.keys() - set(names)):
        raise ValueError(f"unexpected installer(s) for {channel}: {', '.join(extra)}")
    digests = {}
    for name in names:
        path = candidates.get(name)
        if path is None or path.is_symlink() or not path.is_file():
            raise ValueError(f"missing regular installer file: {name}")
        with path.open("rb") as stream:
            digests[name] = sha256(stream)
    return digests


def json_bytes(value):
    return (json.dumps(value, ensure_ascii=False, indent=2) + "\n").encode("utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts-dir", type=Path, required=True, help="read archives and write metadata here")
    parser.add_argument("--tag", required=True)
    parser.add_argument("--require-all", action="store_true", help="require every updater archive")
    parser.add_argument("--require-installers", action="store_true", help="require the exact channel installer set")
    parser.add_argument("--holder-restart-required", action="store_true")
    parser.add_argument("--release-notes-summary", default="")
    parser.add_argument("--ed25519-key-file", type=Path, help="PEM private key for Phase 1 dry runs only")
    parser.add_argument("--ed25519-key-id", default=os.environ.get("RELEASE_ED25519_KEY_ID"))
    sums_source = parser.add_mutually_exclusive_group()
    sums_source.add_argument("--sums-ed25519-key-env", action="store_true",
                             help="sign SUMS with INSTALLER_ED25519_PRIVATE_KEY and INSTALLER_ED25519_KEY_ID")
    sums_source.add_argument("--sums-ed25519-key-file", type=Path, help="PEM key for test fixtures only")
    parser.add_argument("--sums-ed25519-key-id", help="test key ID for --sums-ed25519-key-file (default: dry-run)")
    args = parser.parse_args()
    outputs = args.artifacts_dir
    for name in ("manifest.json.sig", "SHA256SUMS.sig", "SHA256SUMS.asc"):
        (outputs / name).unlink(missing_ok=True)

    match = TAG.fullmatch(args.tag)
    if not match or any(int(n) >= 2**64 for n in match[1].split(".")):
        parser.error("--tag must be a SemVer release tag")

    source = (ROOT / "crates/ddg-agents-update/src/integrity.rs").read_text(encoding="utf-8")
    # Only the explicit Phase 1 initializer opts out; unknown syntax fails closed.
    signing_required = not re.search(
        r"^pub const RELEASE_PUBKEYS:\s*&\[\(&str,\s*\[u8;\s*32\]\)\]\s*=\s*&\[\s*\]\s*;", source, re.M,
    )
    release_env = os.environ.get("RELEASE_ED25519_PRIVATE_KEY", "").strip()
    if signing_required and (not release_env or args.ed25519_key_file or not (args.ed25519_key_id or "").strip()):
        parser.error("Phase 2 requires RELEASE_ED25519_PRIVATE_KEY (PEM) and RELEASE_ED25519_KEY_ID")
    release_key = (release_env.encode("utf-8") + b"\n" if signing_required else
                   args.ed25519_key_file.read_bytes() if args.ed25519_key_file else None)

    sums_key = None
    sums_id = "dry-run" if args.sums_ed25519_key_id is None else args.sums_ed25519_key_id.strip()
    if args.sums_ed25519_key_id is not None and not args.sums_ed25519_key_file:
        parser.error("--sums-ed25519-key-id requires --sums-ed25519-key-file")
    if args.sums_ed25519_key_env:
        sums_env = os.environ.get("INSTALLER_ED25519_PRIVATE_KEY", "").strip()
        sums_id = os.environ.get("INSTALLER_ED25519_KEY_ID", "").strip()
        if not sums_env or not sums_id:
            parser.error("--sums-ed25519-key-env requires INSTALLER_ED25519_PRIVATE_KEY (PEM) and INSTALLER_ED25519_KEY_ID")
        sums_key = sums_env.encode("utf-8") + b"\n"
    elif args.sums_ed25519_key_file:
        if not sums_id:
            parser.error("--sums-ed25519-key-id must not be blank")
        sums_key = args.sums_ed25519_key_file.read_bytes()

    version = args.tag.removeprefix("v")
    channel = "prerelease" if match[2] else "stable"
    artifacts = []
    for platform, (format_, prefix, extension, binaries) in PLATFORMS.items():
        path = outputs / f"ddg-agents-{version}-{platform}.{format_}"
        if args.require_all or path.is_file():
            artifacts.append(inspect_archive(path, platform, prefix, extension, binaries))
    if not artifacts:
        parser.error(f"no platform archives found for {args.tag}")

    manifest = json_bytes({
        "schema_version": 1,
        "version": version,
        "tag": args.tag,
        "channel": channel,
        "published_at": datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z"),
        "protocol_version": 1,
        "holder_protocol_version": 1,
        "holder_restart_required": args.holder_restart_required,
        "min_compatible_schema": 1,
        "release_notes_summary": args.release_notes_summary,
        "artifacts": artifacts,
    })
    # T6 can consume these exact basenames, then explicitly add SUMS and verified signatures.
    digests = {a["name"]: a["sha256"] for a in artifacts}
    digests["manifest.json"] = hashlib.sha256(manifest).hexdigest()
    if args.require_installers:
        digests.update(installer_hashes(outputs, version, channel))
    sums = "".join(f"{digest}  {name}\n" for name, digest in digests.items()).encode("ascii")

    with tempfile.TemporaryDirectory(prefix=".ddg-metadata-", dir=outputs) as directory, ExitStack() as stack:
        staging = Path(directory)
        names = ["manifest.json", "SHA256SUMS"]
        (staging / "manifest.json").write_bytes(manifest)
        (staging / "SHA256SUMS").write_bytes(sums)
        if release_key is not None or sums_key is not None:
            temp_root = Path(tempfile.gettempdir()).resolve()
            if temp_root.is_relative_to(outputs.resolve()):
                raise ValueError("the signing temp directory must be outside the artifact tree")
            # An interrupted signing job must not leave PEMs where artifact collection can pick them up.
            secrets = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="ddg-sign-", dir=temp_root)))
        if release_key is not None:
            manifest_pem = secrets / "manifest.pem"
            manifest_pem.write_bytes(release_key)
            manifest_public = ed25519_public(manifest_pem)
            (staging / "manifest.json.sig").write_bytes(detached_signature(
                staging / "manifest.json", manifest_pem, args.ed25519_key_id or "dry-run",
            ))
            names.append("manifest.json.sig")
        if sums_key is not None:
            sums_pem = secrets / "sums.pem"
            sums_pem.write_bytes(sums_key)
            sums_public = ed25519_public(sums_pem)
            if release_key is not None and sums_public == manifest_public:
                raise ValueError("SUMS requires an independent Ed25519 key (not the manifest signing key)")
            if release_env and not signing_required:
                # A Phase 1 release key is not used to sign the manifest, but must not sign SUMS either.
                release_pem = secrets / "release-env.pem"
                release_pem.write_bytes(release_env.encode("utf-8") + b"\n")
                if sums_public == ed25519_public(release_pem):
                    raise ValueError("SUMS requires an independent Ed25519 key (not RELEASE_ED25519_PRIVATE_KEY)")
            (staging / "SHA256SUMS.sig").write_bytes(detached_signature(staging / "SHA256SUMS", sums_pem, sums_id))
            names.append("SHA256SUMS.sig")
        for name in names:
            (staging / name).replace(outputs / name)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError:
        raise SystemExit("OpenSSL could not sign release metadata (expected an Ed25519 PEM private key)") from None
    except (OSError, ValueError, tarfile.TarError, zipfile.BadZipFile) as error:
        raise SystemExit(str(error)) from None
