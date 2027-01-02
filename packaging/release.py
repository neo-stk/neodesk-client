"""Shared helpers of the package generators under packaging/.

They read a published desktop-v<version> release of neo-stk/neodesk-client
with gh, check its SHA256SUMS against SHA256SUMS.sig and the release key, and
hand the checksums to the generator. The release key is the one in
scripts/collect_desktop_dist.sh, which signs every release.
"""

import base64
import hashlib
import json
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(HERE)
DEFAULT_REPO = os.environ.get("GITHUB_REPOSITORY", "neo-stk/neodesk-client")


def run(*cmd):
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"failed: {' '.join(cmd)}\n{r.stdout}{r.stderr}")
    return r.stdout


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def release_public_key():
    text = open(os.path.join(REPO_ROOT, "scripts/collect_desktop_dist.sh"), encoding="utf-8").read()
    return re.search(r'^RELEASE_PUBLIC_KEY="([A-Za-z0-9+/=]+)"', text, re.M).group(1)


def stable_release(tag, repo, allow_prerelease, target):
    """Returns (release info, version) of a published desktop-v release.
    Exits on a draft, a tag of another form and, unless allow_prerelease,
    a pre-release."""
    info = json.loads(run("gh", "release", "view", tag, "-R", repo, "--json",
                          "tagName,isPrerelease,isDraft,publishedAt"))
    version = tag[len("desktop-v"):] if tag.startswith("desktop-v") else ""
    if not re.fullmatch(r"\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?", version) or info["isDraft"]:
        sys.exit(f"{tag} is not a published desktop-v<version> release")
    if (info["isPrerelease"] or "-" in version) and not allow_prerelease:
        sys.exit(f"{tag} is a pre-release; {target} gets stable releases only")
    return info, version


def download(tag, repo, d, names=()):
    """Downloads SHA256SUMS, SHA256SUMS.sig and the given assets into d."""
    os.makedirs(d, exist_ok=True)
    cmd = ["gh", "release", "download", tag, "-R", repo, "-D", d, "--skip-existing",
           "-p", "SHA256SUMS", "-p", "SHA256SUMS.sig"]
    for n in names:
        cmd += ["-p", n]
    run(*cmd)


def verify_sums(d, names=()):
    """Checks d/SHA256SUMS against d/SHA256SUMS.sig and the release key and
    returns {file name: sha256}. Every name in names must be listed, and
    when the file is in d it must match."""
    sums_path, sig_path = os.path.join(d, "SHA256SUMS"), os.path.join(d, "SHA256SUMS.sig")
    der = bytes.fromhex("302a300506032b6570032100") + base64.b64decode(release_public_key())
    pem = os.path.join(d, "release-key.pem")
    with open(pem, "w") as f:
        f.write("-----BEGIN PUBLIC KEY-----\n" + base64.b64encode(der).decode() + "\n-----END PUBLIC KEY-----\n")
    with open(os.path.join(d, "sig.bin"), "wb") as f:
        f.write(base64.b64decode(open(sig_path).read().strip()))
    r = subprocess.run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", pem, "-rawin",
                        "-in", sums_path, "-sigfile", os.path.join(d, "sig.bin")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit("SHA256SUMS.sig does not verify with the release key")
    sums = {}
    for line in open(sums_path, encoding="utf-8"):
        digest, name = line.split(None, 1)
        sums[name.strip().lstrip("*")] = digest.lower()
    for n in names:
        if n not in sums:
            sys.exit(f"{n} is not in SHA256SUMS")
        path = os.path.join(d, n)
        if os.path.exists(path) and sums[n] != sha256(path):
            sys.exit(f"{n} does not match SHA256SUMS")
    return sums


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)
