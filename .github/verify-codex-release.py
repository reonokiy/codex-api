"""Check the staged upgrade against the official annotated tag and release assets."""
import json
from pathlib import Path
import re
import subprocess
import sys


def upstream(path):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/openai/codex/{path}"]))


tag = sys.argv[1]
release = upstream(f"releases/tags/{tag}")
if release["tag_name"] != tag or release["draft"] or release["prerelease"]:
    raise SystemExit(f"Expected a published stable release for {tag}")

ref = upstream(f"git/ref/tags/{tag}")["object"]
if ref["type"] != "tag":
    raise SystemExit(f"Expected an annotated tag for {tag}")
annotation = upstream(f"git/tags/{ref['sha']}")
if annotation["tag"] != tag or annotation["object"]["type"] != "commit":
    raise SystemExit(f"Expected {tag} to point to a commit")

# git apply --cached leaves the trusted client names and install paths in the worktree.
path = Path("baseline/codex-release.lock.json")
expected = json.loads(path.read_text())
expected.update(
    repository="https://github.com/openai/codex.git",
    tag=tag,
    release=tag.removeprefix("rust-v"),
    tag_object=ref["sha"],
    commit=annotation["object"]["sha"],
    published_at=release["published_at"],
    release_url=release["html_url"],
    prerelease=False,
)
assets = {asset["name"]: asset for asset in release["assets"]}
for client in [expected["binary"], *expected["companions"]]:
    asset = assets.get(client["asset"])
    if not asset or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset["digest"] or ""):
        raise SystemExit(f"Missing official asset or SHA-256 for {client['asset']}")
    client.update(url=asset["browser_download_url"], sha256=asset["digest"].removeprefix("sha256:"))

staged = json.loads(subprocess.check_output(["git", "show", f":{path}"]))
if staged != expected:
    mismatches = sorted(
        key for key in set(expected) | set(staged) if expected.get(key) != staged.get(key)
    )
    raise SystemExit(
        f"The staged Codex baseline does not match the official {tag} release "
        f"(differing keys: {', '.join(mismatches)})"
    )
