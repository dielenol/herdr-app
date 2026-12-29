"""Distribution architecture guards, without downloads or release builds.

Run: uv run --no-project python -m unittest discover -s scripts -p test_distribution.py
"""

import hashlib
import json
import os
import re
import shutil
import sys
import tarfile
import textwrap
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent
KO_WORKFLOW = ROOT / ".github/workflows/windows-ko-build.yml"
KO_ASSET = "herdr-app-ko-windows-x86_64.tar.gz"
KO_MANIFEST = "ko-win-manifest.json"
KO_INSTALLER = "install-windows-ko.ps1"
KO_LATEST = "ko-win-latest"
KO_TEST_TOKEN = "publish-test-token"

# File-backed GitHub API and upload doubles, only on the publish step's private PATH.
FAKE_GITHUB = r'''
import json, os, re, sys
from pathlib import Path

state = Path("../github.json")
db = json.loads(state.read_text())
refs, releases = db["refs"], db["releases"]
args = sys.argv[1:]
tool = Path(sys.argv[0]).name
db["calls"].append([tool, *args])

def finish(output=None, status=0, *, changed=None):
    if changed and changed == os.getenv("LOSE_RESPONSE"):
        # A cancellation here would prevent even the publisher's recovery code from running.
        state.with_name("cancelled.json").write_text(json.dumps(db))
        status = 19
    state.write_text(json.dumps(db))
    if output is not None:
        print(output if isinstance(output, str) else json.dumps(output), end="")
    sys.exit(status)

def find_asset(asset_id):
    return next((r, name, a) for r in releases.values() for name, a in r["assets"].items()
                if a["id"] == int(asset_id))

def find_release(release_id):
    return releases[str(release_id)]

def published(tag):
    return next((r for r in releases.values() if r["tag_name"] == tag and not r["draft"]), None)

def response(r):
    return dict(r, assets=list(r["assets"].values()))

if tool == "curl":
    assert args[0] == "-q" and "-L" not in args and "--location" not in args
    assert args[args.index("--connect-timeout") + 1] == "30" and args[args.index("--max-time") + 1] == "600"
    assert all(TEST_TOKEN not in arg and "Authorization:" not in arg for arg in args)
    assert "GH_TOKEN" not in os.environ and args[args.index("-K") + 1] == "-"
    assert sys.stdin.read() == f'header = "Authorization: Bearer {TEST_TOKEN}"\n'
    assert "--fail-with-body" in args
    headers = [args[i+1] for i, arg in enumerate(args) if arg == "-H"]
    assert "Accept: application/vnd.github+json" in headers
    assert "X-GitHub-Api-Version: 2022-11-28" in headers
    assert "Content-Type: application/octet-stream" in headers
    match = re.fullmatch(r"https://uploads\.github\.com/repos/dielenol/herdr-app/releases/(\d+)/assets\?name=([\w.-]+)", args[-1])
    r, name = find_release(match[1]), match[2]
    assert args[args.index("--data-binary") + 1] == "@" + name and name not in r["assets"]
    staged = "next-" + os.environ["GITHUB_SHA"][:12] + "-ko-win-manifest.json"
    assert r["draft"] or (r["tag_name"] == "ko-win-latest" and name == staged)
    if os.getenv("FAIL_UPLOAD") == name:
        print("transfer failed " + TEST_TOKEN, file=sys.stderr)
        finish({"message": "upload refused " + TEST_TOKEN}, status=22)
    db["id"] += 1
    item = dict(id=db["id"], name=name, state="uploaded", data=Path(name).read_text())
    r["assets"][name] = item
    if os.getenv("STARTER") == name:
        item.update(state="starter", data="")
        finish({"message": "bad gateway"}, status=22)
    if os.getenv("MOVE_HEAD") == r["tag_name"] and name in ("ko-win-manifest.json", staged):
        db["head"] = "f" * 40
    if os.getenv("STALE_ASSETS"):
        db["stale_asset"] = name
    if os.getenv("BAD_RESPONSE") == "upload":
        finish(dict(item, state="starter"))
    finish(item, changed="stage" if not r["draft"] else None)

if tool == "gh" and args[0] == "api":
    assert args[1].startswith("repos/dielenol/herdr-app/")
    endpoint = args[1].split("/", 3)[3]
    fields = dict(v.split("=", 1) for v in args[2:] if "=" in v)
    method = args[args.index("--method") + 1] if "--method" in args else "GET"
    if endpoint == "git/ref/heads/codex/korean":
        assert method == "GET"
        finish(dict(object=dict(sha=db.get("head", os.environ["BRANCH_HEAD"]))))
    if endpoint.startswith("git/matching-refs/"):
        finish([dict(ref="refs/tags/" + key, object=dict(sha=value)) for key, value in refs.items()])
    if endpoint == "git/refs":
        tag = fields["ref"].removeprefix("refs/tags/")
        assert method == "POST" and tag.startswith("ko-win-") and tag not in refs
        refs[tag] = fields["sha"]
        finish({})
    if endpoint == "git/refs/tags/ko-win-latest":
        assert method == "PATCH" and fields["force"] == "true"
        refs["ko-win-latest"] = fields["sha"]
        finish({}, changed="ref")
    if endpoint.startswith("releases?"):
        assert method == "GET" and "--slurp" in args and "--paginate" in args
        stale = os.getenv("STALE_RELEASES", "")
        count = int(stale) if stale.isdigit() else int(stale == "once")
        if releases and (stale == "always" or db.get("stale_reads", 0) < count):
            db["stale_reads"] = db.get("stale_reads", 0) + 1
            finish([[], []])
        listed = [response(r) for r in releases.values()]
        if stale == "draft":
            listed = [dict(r, draft=True, published_at=None) for r in listed]
        finish([[], listed])
    if endpoint.startswith("releases/tags/"):
        assert method == "GET" and "--include" in args
        tag = endpoint.split("/")[-1]
        r = published(tag)
        if os.getenv("FAIL_TAG_LOOKUP") == tag:
            finish("HTTP/2.0 503 Service Unavailable\r\n\r\n{}", status=1)
        if not r or os.getenv("HIDE_PUBLIC") == tag:
            finish("HTTP/2.0 404 Not Found\r\n\r\n{}", status=1)
        finish("HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n" + json.dumps(response(r)))
    if endpoint == "releases":
        tag = fields["tag_name"]
        # GitHub permits duplicate drafts. Only publication enforces a unique tag.
        assert method == "POST" and tag in refs
        assert args[args.index("draft=true") - 1] == args[args.index("prerelease=true") - 1] == "-F"
        assert fields["target_commitish"] == os.environ["GITHUB_SHA"]
        assert tag in fields["name"] and fields["target_commitish"] in fields["body"]
        release_id = 1000 + len(releases)
        url = f"https://uploads.github.com/repos/dielenol/herdr-app/releases/{release_id}/assets"
        r = releases[str(release_id)] = dict(tag_name=tag, draft=True, prerelease=True, id=release_id, assets={},
                                             published_at=None, body=fields["body"], target_commitish=fields["target_commitish"],
                                             upload_url=url + "{?name,label}")
        if os.getenv("OTHER_TARGET"):
            r["target_commitish"] = "master"
            if os.getenv("OTHER_TARGET") == "changed-ref":
                refs[tag] = "d" * 40
        if os.getenv("BAD_RESPONSE") == "create":
            finish(dict(response(r), upload_url="https://other.invalid/assets"))
        finish(response(r), changed="create")
    if endpoint.startswith("releases/assets/"):
        release, old, item = find_asset(endpoint.split("/")[-1])
        if method == "GET":
            if "Accept: application/octet-stream" in args:
                finish(item["data"] + ("!" if os.getenv("CORRUPT") == old else ""))
            finish(db.get("stale_metadata", {}).pop(str(item["id"]), item))
        if method == "DELETE":
            # The API will also delete a public asset. The publisher must protect it.
            del release["assets"][old]
            finish(changed="delete-previous" if old.startswith("previous-") else "clobber")
        assert release["tag_name"] == "ko-win-latest" and old.endswith("ko-win-manifest.json")
        assert method == "PATCH"
        if fields["name"] in release["assets"]:
            finish({"message": "already_exists"}, status=1)
        if os.getenv("FAIL_RENAME") == old:
            finish(status=17)
        if os.getenv("STALE_ROLLBACK") == old:
            db["before_rotation"] = [a.copy() for a in release["assets"].values()]
        item["name"] = fields["name"]
        release["assets"][fields["name"]] = release["assets"].pop(old)
        if os.getenv("BAD_RENAME") == old:
            finish(dict(item, id=0))
        finish(item, changed="rename-" + old)
    if endpoint.endswith("/assets?per_page=100"):
        assert method == "GET"
        r = find_release(endpoint.split("/")[1])
        items = list(r["assets"].values())
        if r["tag_name"] == "ko-win-latest" and "before_rotation" in db:
            items = db["before_rotation"]
            if os.getenv("STALE_METADATA"):
                db["stale_metadata"] = {str(a["id"]): a for a in items}
            db["lag_count"] = db.get("lag_count", 1) - 1
            if not os.getenv("PERSIST_STALE") and db["lag_count"] <= 0:
                del db["before_rotation"]
        stale = db.pop("stale_asset", None)
        if stale:
            # A replica has the name but not the new upload's ID yet.
            items = [dict(a, id=999999) if a["name"] == stale else a for a in items]
        finish(items)
    if re.fullmatch(r"releases/\d+", endpoint):
        r = find_release(endpoint.split("/")[1])
        if method == "GET":
            if os.getenv("STALE_RELEASES") == "draft":
                finish(dict(response(r), draft=True, published_at=None))
            finish(response(r))
        assert method == "PATCH" and args[args.index("prerelease=true") - 1] == "-F"
        if "draft" in fields:
            assert args[args.index("draft=false") - 1] == "-F"
            if published(r["tag_name"]):
                finish({"message": "already_exists"}, status=1)
            r["draft"] = False
            r["published_at"] = "2026-12-29T00:00:00Z"
            if os.getenv("BAD_RESPONSE") == "publish":
                finish(dict(response(r), draft=True))
            finish(response(r), changed="publish")
        assert not r["draft"] and r["tag_name"] == "ko-win-latest"
        r["body"] = fields["body"]
        if os.getenv("BAD_RESPONSE") == "notes":
            finish(dict(response(r), prerelease=False))
        finish(response(r), changed="notes")
raise AssertionError(args)
'''


class DistributionTests(unittest.TestCase):
    def setUp(self):
        self.work = tempfile.TemporaryDirectory(prefix="herdr-distribution-")
        self.addCleanup(self.work.cleanup)
        self.bin = Path(self.work.name)
        self.stub("uname", 'case "$1" in -s) echo "$TEST_OS";; -m) echo "$TEST_ARCH";; esac')
        self.stub("curl", 'echo "unexpected download" >&2; exit 97')
        self.stub("cargo", 'echo "unexpected build" >&2; exit 97')
        self.stub("sysctl", 'exit 1')

    def stub(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o755)

    def run_script(self, script, os_name, arch, *args):
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", TEST_OS=os_name, TEST_ARCH=arch)
        return subprocess.run(
            [str(ROOT / script), *args], cwd=ROOT, env=env,
            capture_output=True, text=True, check=False,
        )

    def test_intel_mac_installer_stops_before_download(self):
        for arch in ("x86_64", "amd64"):
            with self.subTest(arch=arch):
                result = self.run_script("distribution/install.sh", "Darwin", arch)
                self.assertEqual(result.returncode, 1)
                self.assertIn("Intel Macs aren't supported; build from source", result.stderr)
                self.assertNotIn("unexpected download", result.stderr)

    def test_windows_shells_are_pointed_at_the_powershell_installer(self):
        for os_name in ("MINGW64_NT-10.0-26300", "MSYS_NT-10.0-26300", "CYGWIN_NT-10.0-26300"):
            with self.subTest(os_name=os_name):
                result = self.run_script("distribution/install.sh", os_name, "x86_64")
                self.assertEqual(result.returncode, 1)
                self.assertIn("/app/install.ps1 | iex", result.stderr)
                self.assertNotIn("unexpected download", result.stderr)

    def test_unknown_os_installer_names_it(self):
        result = self.run_script("distribution/install.sh", "FreeBSD", "x86_64")
        self.assertEqual(result.returncode, 1)
        self.assertIn("no build for FreeBSD", result.stderr)
        self.assertNotIn("unexpected download", result.stderr)

    def test_rosetta_mac_installer_uses_arm64(self):
        for key in ("hw.optional.arm64", "sysctl.proc_translated"):
            with self.subTest(key=key):
                self.stub("sysctl", f'[ "$2" = "{key}" ] && echo 1')
                self.stub("curl", '''while [ "$#" -gt 0 ]; do
  if [ "$1" = -o ]; then
    printf '%s' '{"version":"test","macos-aarch64":{"url":"test","sha256":"test"}}' > "$2"
    exit 0
  fi
  shift
done
exit 97''')
                result = self.run_script("distribution/install.sh", "Darwin", "x86_64")
                self.assertEqual(result.returncode, 1)
                self.assertIn("Installing Herdr test for macos-aarch64", result.stdout)
                self.assertIn("download is damaged", result.stderr)
                self.assertNotIn("Intel Macs", result.stderr)

    def download_url(self, url, releases="https://releases.example", installed=False):
        """The URL install.sh downloads the app from, for a manifest giving `url`."""
        home = Path(self.work.name) / "home"
        data = home / ".local/share"
        shutil.rmtree(data / "herdr-app", ignore_errors=True)
        (data / "herdr-app" if installed else data).mkdir(parents=True, exist_ok=True)
        log = Path(self.work.name) / "urls"
        log.unlink(missing_ok=True)
        manifest = Path(self.work.name) / "latest.json"
        manifest.write_text('{"version":"1.0.0","targets":{"linux-x86_64":{"url":"%s","sha256":"x"}}}' % url)
        self.stub("curl", f'''out=; url=; prev=
for a; do
  if [ "$prev" = -o ]; then out=$a; else case $a in -*) ;; *) url=$a ;; esac; fi
  prev=$a
done
echo "$url" >> "{log}"
case $url in */latest.json) cp "{manifest}" "$out"; exit 0 ;; esac
exit 22''')
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", TEST_OS="Linux", TEST_ARCH="x86_64",
                   HOME=str(home), XDG_DATA_HOME=str(data), HERDR_RELEASES_URL=releases)
        # The install counter also probes the host's system-wide macOS app, even in a Linux fixture.
        script = (ROOT / "distribution/install.sh").read_text()
        installer = self.bin / "installer.sh"
        installer.write_text(script.replace(" /Applications/Herdr.app;", ' "$HOME/SystemApplications/Herdr.app";'))
        result = subprocess.run(["sh", str(installer)], cwd=ROOT, env=env,
                                capture_output=True, text=True, check=False)
        self.assertIn("download failed", result.stderr)
        return log.read_text().splitlines()[-1]

    def test_installer_marks_plain_release_downloads_for_the_counter(self):
        r = "https://releases.example"
        tarball = f"{r}/app/1.0.0/herdr-app-linux-x86_64.tar.gz"
        self.assertEqual(self.download_url(tarball), f"{tarball}?src=install")
        self.assertEqual(self.download_url(tarball, installed=True), f"{tarball}?src=reinstall")
        # A mirror's query (a signed URL) or fragment, or another host: exactly as given.
        for url in (f"{tarball}?sig=a%2Fb&exp=1", f"{tarball}?src=update", f"{tarball}#x",
                    "https://mirror.example/app/1.0.0/herdr-app-linux-x86_64.tar.gz",
                    "https://releases.example.evil/app/1.0.0/herdr-app-linux-x86_64.tar.gz"):
            with self.subTest(url=url):
                self.assertEqual(self.download_url(url), url)
        # A test server elsewhere marks its own URLs.
        local = "http://127.0.0.1:8000/e2e"
        self.assertEqual(self.download_url(f"{local}/app/1.0.0/a.tar.gz", releases=local), f"{local}/app/1.0.0/a.tar.gz?src=install")

    def mac_installer(self, signature, status, verify_status=0):
        home = self.bin / "home"
        (home / ".local/bin").mkdir(parents=True)
        (home / ".local/bin/herdr-core").touch()
        source = self.bin / "source/Herdr.app/Contents"
        source.mkdir(parents=True)
        plist = b"signed release plist must stay unchanged"
        (source / "Info.plist").write_bytes(plist)
        archive = self.bin / "release.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(source.parent, arcname="Herdr.app")
        sha = hashlib.sha256(archive.read_bytes()).hexdigest()
        manifest = self.bin / "manifest.json"
        manifest.write_text('{"version":"1.0.0","targets":{"macos-aarch64":{"url":"release","sha256":"%s"}}}' % sha)
        self.stub("curl", f'''url=; out=; prev=
for a; do
  if [ "$prev" = -o ]; then out=$a; else case $a in -*) ;; *) url=$a ;; esac; fi
  prev=$a
done
case $url in */latest.json) cp "{manifest}" "$out" ;; release) cp "{archive}" "$out" ;; *) exit 97 ;; esac''')
        installed = home / "Applications/Herdr.app/Contents/Info.plist"
        installed.parent.mkdir(parents=True)
        installed.write_bytes(b"previous installed app")
        fixture = self.bin / "signature.txt"
        fixture.write_text(signature)
        log = self.bin / "codesign.log"
        self.stub("codesign", f'''echo "$*" >> "{log}"
case "$1" in
  -dvv) cat "{fixture}" >&2; exit {status} ;;
  --verify) exit {verify_status} ;;
  --force) exit 0 ;;
  *) exit 97 ;;
esac''')
        plist_log = self.bin / "plist.log"
        self.stub("PlistBuddy", f'''echo "$*" >> "{plist_log}"
printf 'dev PATH added' >> "$3"''')
        # Remap only the system tools in a scratch copy; production uses absolute paths.
        script = (ROOT / "distribution/install.sh").read_text()
        self.assertNotIn("\n    codesign ", script)
        script = script.replace("/usr/bin/codesign", str(self.bin / "codesign"))
        script = script.replace("/usr/libexec/PlistBuddy", str(self.bin / "PlistBuddy"))
        installer = self.bin / "install.sh"
        installer.write_text(script)
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", TEST_OS="Darwin",
                   TEST_ARCH="arm64", HOME=str(home))
        result = subprocess.run(["sh", str(installer)], cwd=ROOT, env=env,
                                capture_output=True, text=True, check=False)
        return result, installed.read_bytes(), log.read_text().splitlines(), plist_log.exists(), plist

    def test_mac_installer_preserves_certificate_signed_bundle(self):
        fixture = (ROOT / "scripts/fixtures/codesign/developer-id.txt").read_text()
        result, installed, calls, edited, plist = self.mac_installer(fixture, 0)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(installed, plist)
        self.assertFalse(edited)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[0].startswith("-dvv "))
        self.assertTrue(calls[1].startswith("--verify --deep --strict "))

    def test_mac_installer_prepares_adhoc_bundle(self):
        self.check_dev_installer("adhoc", 0)

    def test_mac_installer_prepares_unsigned_bundle(self):
        self.check_dev_installer("unsigned", 1)

    def check_dev_installer(self, fixture_name, status):
        fixture = (ROOT / f"scripts/fixtures/codesign/{fixture_name}.txt").read_text()
        result, installed, calls, edited, plist = self.mac_installer(fixture, status)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(installed, plist + b"dev PATH added")
        self.assertTrue(edited)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[1].startswith("--force --sign - "))

    def test_mac_installer_unknown_signature_leaves_installed_app_untouched(self):
        result, installed, calls, edited, _ = self.mac_installer("codesign: internal error", 1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot determine app signature: codesign: internal error", result.stderr)
        self.assertEqual(installed, b"previous installed app")
        self.assertFalse(edited)
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0].startswith("-dvv "))

    def test_mac_installer_invalid_release_leaves_installed_app_untouched(self):
        fixture = (ROOT / "scripts/fixtures/codesign/developer-id.txt").read_text()
        result, installed, calls, edited, _ = self.mac_installer(fixture, 0, verify_status=1)
        self.assertEqual(result.returncode, 1)
        self.assertIn("invalid app signature", result.stderr)
        self.assertEqual(installed, b"previous installed app")
        self.assertFalse(edited)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[1].startswith("--verify --deep --strict "))

    def test_intel_mac_package_stops_before_build(self):
        for args in ((), ("x86_64-apple-darwin",)):
            with self.subTest(args=args):
                result = self.run_script("scripts/package", "Darwin", "x86_64", *args)
                self.assertEqual(result.returncode, 1)
                self.assertIn("Intel Macs aren't supported; build from source", result.stderr)
                self.assertNotIn("unexpected build", result.stderr)

    def test_supported_installers_still_try_download(self):
        for os_name, arch in (("Darwin", "arm64"), ("Linux", "x86_64"), ("Linux", "aarch64")):
            with self.subTest(os=os_name, arch=arch):
                result = self.run_script("distribution/install.sh", os_name, arch)
                self.assertEqual(result.returncode, 1)
                self.assertIn("unexpected download", result.stderr)
                self.assertNotIn("Intel Macs", result.stderr)

    def test_packages_keep_full_notices_on_every_platform(self):
        checkout = self.bin / "checkout"
        for path in [
            "Cargo.toml", "LICENSE", "THIRD-PARTY-NOTICES", "scripts/package",
            "assets/icons/herdr-ui-icon-clean.svg", "assets/icons/Herdr.icns",
        ]:
            destination = checkout / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / path, destination)
        sign = checkout / "scripts/mac-sign"
        sign.write_text("#!/bin/sh\nexit 0\n")
        sign.chmod(0o755)
        release = checkout / "target/release"
        release.mkdir(parents=True)
        for name in ("herdr-app", "herdr-app.exe"):
            (release / name).write_bytes(b"test binary")
        self.stub("cargo", "exit 0")
        for os_name, arch, target, prefix in (
            ("Linux", "x86_64", "linux-x86_64", "herdr-app"),
            ("Darwin", "arm64", "macos-aarch64", "Herdr.app/Contents/Resources"),
            ("MINGW64_NT", "x86_64", "windows-x86_64", "herdr-app"),
        ):
            with self.subTest(target=target):
                result = self.run_script(checkout / "scripts/package", os_name, arch)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                with tarfile.open(checkout / f"dist/herdr-app-{target}.tar.gz") as archive:
                    for name in ("LICENSE", "THIRD-PARTY-NOTICES"):
                        self.assertEqual(
                            archive.extractfile(f"{prefix}/{name}").read(),
                            (ROOT / name).read_bytes(),
                        )
        self.stub("cargo", 'echo "unexpected build" >&2; exit 97')
        for name in ("LICENSE", "THIRD-PARTY-NOTICES"):
            notice = checkout / name
            original = notice.read_bytes()
            for state in ("empty", "missing"):
                with self.subTest(notice=name, state=state):
                    if state == "empty":
                        notice.write_bytes(b"")
                    else:
                        notice.unlink()
                    result = self.run_script(checkout / "scripts/package", "Linux", "x86_64")
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(f"{name} is missing or empty", result.stderr)
                    self.assertNotIn("unexpected build", result.stderr)
            notice.write_bytes(original)

    def test_supported_packages_still_try_build(self):
        for os_name, arch in (("Darwin", "arm64"), ("Linux", "x86_64"), ("Linux", "aarch64")):
            with self.subTest(os=os_name, arch=arch):
                result = self.run_script("scripts/package", os_name, arch)
                self.assertEqual(result.returncode, 97)
                self.assertIn("unexpected build", result.stderr)
                self.assertNotIn("Intel Macs", result.stderr)

    def run_ko_step(self, name, **variables):
        """Run the actual workflow's bash block against only the scratch checkout."""
        step = KO_WORKFLOW.read_text().split(f"      - name: {name}\n", 1)[1].split("\n      - ", 1)[0]
        code = textwrap.dedent(step.split("        run: |\n", 1)[1])
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", **variables)
        if name == "Publish Korean prerelease":
            # Never fall back to a real GitHub CLI or credentials.
            env = dict(variables, PATH=str(self.bin), GH_TOKEN=variables.get("GH_TOKEN", KO_TEST_TOKEN), GH_REPO="dielenol/herdr-app",
                       PUBLISH_RETRY_DELAY="0")
        return subprocess.run([shutil.which("bash"), "-eo", "pipefail", "-c", code], cwd=self.bin, env=env,
                              capture_output=True, text=True, check=False)

    def test_ko_workflow_is_manual_and_limits_release_permissions(self):
        workflow = KO_WORKFLOW.read_text()
        before, publish = workflow.split("\n  publish:\n")
        self.assertIn("on:\n  workflow_dispatch:\n", before)
        self.assertNotRegex(before, r"(?m)^  (push|pull_request|schedule):")
        for name, kind, default in (("publish_release", "boolean", "false"), ("run_tests", "boolean", "true"),
                                    ("tag_suffix", "string", '""')):
            self.assertRegex(before, rf"(?m)^      {name}:\n(?:        .*\n)*?        type: {kind}\n        default: {default}$")
        self.assertIn("permissions:\n  contents: read", before)
        self.assertNotIn("contents: write", before)
        self.assertIn("runs-on: windows-2022", before)
        self.assertIn("submodules: true", before)
        self.assertIn("persist-credentials: false", before)
        self.assertIn(r"LIBCLANG_PATH: 'C:\Program Files\LLVM\bin'", before)
        self.assertIn("inputs.publish_release && inputs.run_tests && github.repository == 'dielenol/herdr-app' && "
                      "github.triggering_actor == 'dielenol' && github.ref == 'refs/heads/codex/korean'",
                      " ".join(publish.split()))
        self.assertIn("runs-on: ubuntu-latest", publish)
        self.assertIn("permissions:\n      contents: write", publish)
        self.assertNotIn("actions/checkout", publish)
        self.assertIn("retention-days: 30", before)
        self.assertIn("dist/install-windows-ko.ps1", before)
        self.assertIn('name: herdr-app-ko-windows-x86_64', publish)
        release = (ROOT / ".github/workflows/release.yml").read_text()
        for original in ((ROOT / ".github/workflows/ci.yml").read_text(), release):
            for key in ("RUST_TOOLCHAIN", "ZIG_VERSION"):
                self.assertIn(re.search(rf"(?m)^  {key}: .+$", original)[0], before)
        for action in re.findall(r"uses: (\S+)", workflow):
            self.assertRegex(action, r"@[0-9a-f]{40}$")
            self.assertIn(action, release)

    def test_ko_release_tag_cannot_escape_its_namespace(self):
        self.assertIn("TAG_SUFFIX: ${{ inputs.tag_suffix }}", KO_WORKFLOW.read_text())
        for suffix in ("", "v0.1.21-6cd58ca", "1_a"):
            result = self.run_ko_step("Validate release tag", TAG_SUFFIX=suffix)
            self.assertEqual(result.returncode, 0, result.stderr)
        for suffix in ("latest", "Latest", "-", "a..b", "a.lock", "a.", "HEAD/x", "x\nGITHUB_ENV=bad", "a;exit 0"):
            with self.subTest(suffix=suffix):
                result = self.run_ko_step("Validate release tag", TAG_SUFFIX=suffix)
                self.assertNotEqual(result.returncode, 0)

    def test_ko_publish_requires_tests_before_checkout(self):
        for publish in ("true", "false"):
            for tests in ("true", "false"):
                result = self.run_ko_step("Validate release tag", TAG_SUFFIX="", PUBLISH_RELEASE=publish, RUN_TESTS=tests)
                if publish == "true" and tests == "false":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("run_tests=true", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)

    def test_ko_rejects_missing_sources_and_wrong_executable(self):
        for path in ("defaults/i18n/ko.json", "scripts/install-windows-ko.ps1"):
            self.assertNotEqual(self.run_ko_step("Verify Korean sources").returncode, 0)
            (self.bin / path).parent.mkdir(parents=True, exist_ok=True)
            (self.bin / path).write_text("fixture")
        self.assertEqual(self.run_ko_step("Verify Korean sources").returncode, 0)
        (self.bin / "Cargo.toml").write_text('version = "0.1.21"\n')
        (self.bin / "target/release").mkdir(parents=True)
        self.stub("target/release/herdr-app.exe", 'test "$1" = --version && printf "herdr-app 0.1.21\\r\\n"')
        self.assertEqual(self.run_ko_step("Smoke test the Windows executable").returncode, 0)
        self.stub("target/release/herdr-app.exe", 'echo "herdr-app 0.1.20"')
        self.assertNotEqual(self.run_ko_step("Smoke test the Windows executable").returncode, 0)

    def test_ko_build_unsets_both_release_variables_and_uses_ci_test_selection(self):
        workflow = KO_WORKFLOW.read_text()
        self.assertNotIn("scripts/package", workflow)
        self.assertIn("Test Windows app\n        if: inputs.run_tests", workflow)
        self.stub("cargo", '''[ "$*" = "build --release --locked" ] &&
  [ -z "${HERDR_APP_RELEASE+x}" ] && [ -z "${HERDR_RELEASES_URL+x}" ] &&
  [ "$HERDR_APP_KOREAN_BUILD" = 1 ] && echo "source build"''')
        result = self.run_ko_step("Build without upstream app updates", HERDR_APP_RELEASE="1",
                                  HERDR_RELEASES_URL="https://upstream.invalid")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "source build")
        (self.bin / "tests").mkdir()
        for name in ("shot_pixels", "api_lock", "notices"):
            (self.bin / f"tests/{name}.rs").touch()
        self.stub("cargo", 'echo "$*"')
        result = self.run_ko_step("Test Windows app")
        self.assertEqual(result.returncode, 0, result.stderr)
        compile_only, tests, korean = result.stdout.splitlines()
        self.assertIn("--no-run", compile_only)
        self.assertTrue(tests.startswith("test --locked -p herdr-app "))
        self.assertIn("--bins", tests)
        self.assertIn("--test api_lock", tests)
        self.assertIn("--test notices", tests)
        self.assertNotIn("shot_pixels", tests)
        self.assertIn("--bin herdr-app korean_build", korean)

    def test_ko_package_manifest_checksums_and_notices(self):
        self.stub("python", f'exec "{sys.executable}" "$@"')
        for path in ("LICENSE", "THIRD-PARTY-NOTICES", "assets/icons/herdr-ui-icon-clean.svg",
                     "Cargo.toml", "distribution/core-version", "scripts/install-windows-ko.ps1"):
            destination = self.bin / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / path, destination)
        exe = self.bin / "target/release/herdr-app.exe"
        exe.parent.mkdir(parents=True)
        exe.write_bytes(b"MZ\x00test executable")
        env = dict(GITHUB_REPOSITORY="dielenol/herdr-app", GITHUB_SHA="b" * 40, TAG_SUFFIX="v1")
        result = self.run_ko_step("Package and verify Windows app", **env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        dist = self.bin / "dist"
        self.assertEqual((dist / "install-windows-ko.ps1").read_bytes(), (ROOT / "scripts/install-windows-ko.ps1").read_bytes())
        archive = dist / KO_ASSET
        with tarfile.open(archive) as package:
            sources = {"herdr-app.exe": exe, "herdr-app.svg": ROOT / "assets/icons/herdr-ui-icon-clean.svg",
                       "LICENSE": ROOT / "LICENSE", "THIRD-PARTY-NOTICES": ROOT / "THIRD-PARTY-NOTICES"}
            self.assertCountEqual(package.getnames(), [f"herdr-app/{name}" for name in sources])
            for name, source in sources.items():
                self.assertEqual(package.extractfile(f"herdr-app/{name}").read(), source.read_bytes())
        sha = hashlib.sha256(archive.read_bytes()).hexdigest()
        self.assertEqual((dist / "SHA256SUMS.txt").read_text(), f"{sha}  {KO_ASSET}\n")
        self.assertEqual(json.loads((dist / "ko-win-manifest.json").read_text()), {
            "version": re.search(r'(?m)^version = "(.+)"$', (ROOT / "Cargo.toml").read_text())[1],
            "commit": env["GITHUB_SHA"], "core_min": (ROOT / "distribution/core-version").read_text().strip(),
            "target": "windows-x86_64", "asset": KO_ASSET, "sha256": sha, "release_tag": "ko-win-v1",
            "url": f"https://github.com/dielenol/herdr-app/releases/download/ko-win-v1/{KO_ASSET}",
        })
        result = self.run_ko_step("Package and verify Windows app", **dict(env, TAG_SUFFIX=""))
        self.assertEqual(result.returncode, 0, result.stderr)
        rolling = json.loads((dist / "ko-win-manifest.json").read_text())
        self.assertEqual(rolling["release_tag"], f"ko-win-v{rolling['version']}-bbbbbbbbbbbb")
        self.assertTrue(rolling["url"].endswith(f"/{rolling['release_tag']}/{KO_ASSET}"))
        for name in ("LICENSE", "THIRD-PARTY-NOTICES"):
            with self.subTest(name=name):
                (self.bin / name).write_bytes(b"")
                result = self.run_ko_step("Package and verify Windows app", **env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(name, result.stderr)
                shutil.copy2(ROOT / name, self.bin / name)

    def ko_publish_fixture(self, commit, suffix="", head=None):
        self.stub("python3", f'exec "{sys.executable}" "$@"')
        for name in ("gh", "curl"):
            tool = self.bin / name
            tool.write_text(f"#!{sys.executable}\nTEST_TOKEN = {KO_TEST_TOKEN!r}\n" + FAKE_GITHUB)
            tool.chmod(0o755)
        self.github = self.bin / "github.json"
        if not self.github.exists():
            self.github.write_text(json.dumps(dict(id=0, refs={}, releases={}, calls=[])))
        self.dist = self.bin / "dist"
        self.dist.mkdir(exist_ok=True)
        self.publish_env = dict(GITHUB_REPOSITORY="dielenol/herdr-app", GITHUB_SHA=commit, TAG_SUFFIX=suffix, BRANCH_HEAD=head or commit,
                                GITHUB_TRIGGERING_ACTOR="dielenol", GITHUB_REF="refs/heads/codex/korean")
        self.staged = f"next-{commit[:12]}-{KO_MANIFEST}"
        tag = "ko-win-" + (suffix or f"v0.1.21-{commit[:12]}")
        data = ("archive-" + commit).encode()
        digest = hashlib.sha256(data).hexdigest()
        (self.dist / KO_ASSET).write_bytes(data)
        (self.dist / "SHA256SUMS.txt").write_text(f"{digest}  {KO_ASSET}\n")
        (self.dist / KO_INSTALLER).write_text("test installer " + commit)
        (self.dist / KO_MANIFEST).write_text(json.dumps(dict(
            version="0.1.21", commit=commit, core_min="0.1.11", release_tag=tag, target="windows-x86_64",
            sha256=digest, asset=KO_ASSET, url=f"https://github.com/dielenol/herdr-app/releases/download/{tag}/{KO_ASSET}",
        )))
        return tag

    def publish_ko(self, success=True, **overrides):
        result = self.run_ko_step("Publish Korean prerelease", **dict(self.publish_env, **overrides))
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        return self.github_snapshot()

    def github_snapshot(self, path=None):
        # Project the ID-keyed server state by tag only after checking for accidental duplicate drafts.
        db = json.loads((path or self.github).read_text())
        by_tag = {r["tag_name"]: r for r in db["releases"].values()}
        self.assertEqual(len(by_tag), len(db["releases"]), "Duplicate release tag in server state")
        return dict(db, releases=by_tag)

    def restore_github(self, db):
        by_id = {str(r["id"]): r for r in db["releases"].values()}
        self.github.write_text(json.dumps(dict(db, releases=by_id)))

    def assert_ko_installable(self, db, expected, bootstrap=None):
        # Follow the same public URLs as a fresh install, even if the ref or notes still lag.
        releases = db["releases"]
        self.assertFalse(releases[expected]["draft"])
        self.assertFalse(releases[KO_LATEST]["draft"])
        rolling = releases[KO_LATEST]["assets"]
        self.assertEqual(rolling[KO_INSTALLER]["state"], "uploaded")
        if bootstrap is not None:
            self.assertEqual(rolling[KO_INSTALLER], bootstrap)
        pointer = rolling.get(KO_MANIFEST) or rolling["previous-" + KO_MANIFEST]
        self.assertEqual(pointer["state"], "uploaded")
        immutable = releases[expected]["assets"]
        self.assertEqual(set(immutable), {KO_ASSET, KO_MANIFEST, "SHA256SUMS.txt", KO_INSTALLER})
        self.assertEqual(pointer["data"], immutable[KO_MANIFEST]["data"])
        doc = json.loads(pointer["data"])
        self.assertEqual(doc["release_tag"], expected)
        self.assertEqual(doc["commit"], db["refs"][expected])
        self.assertEqual(doc["sha256"], hashlib.sha256(immutable[KO_ASSET]["data"].encode()).hexdigest())

    def assert_ko_rolling(self, db, expected, bootstrap=None):
        self.assert_ko_installable(db, expected, bootstrap)
        self.assertIn(KO_MANIFEST, db["releases"][KO_LATEST]["assets"])
        self.assertEqual(db["refs"][KO_LATEST], db["refs"][expected])
        self.assertIn(expected, db["releases"][KO_LATEST]["body"])

    def test_ko_publish_uses_created_ids_even_if_releases_never_list_the_new_drafts(self):
        tag = self.ko_publish_fixture("a" * 40)
        db = self.publish_ko(STALE_RELEASES="always", STALE_ASSETS="1")
        self.assertGreater(db["stale_reads"], 0)
        self.assertEqual(set(db["releases"]), {tag, KO_LATEST})
        self.assertTrue(all(r["prerelease"] for r in db["releases"].values()))
        self.assert_ko_rolling(db, tag)

    def test_ko_upload_passes_token_only_on_curl_stdin(self):
        self.ko_publish_fixture("a" * 40)
        db = self.publish_ko()
        uploads = [args for args in db["calls"] if args[0] == "curl"]
        self.assertEqual(len(uploads), 6)
        for args in uploads:
            # The curl double also checks the exact header it receives on stdin.
            self.assertEqual(args[args.index("-K") + 1], "-")
            self.assertNotIn(KO_TEST_TOKEN, " ".join(args))
            self.assertNotIn("Authorization:", " ".join(args))

    def test_ko_invalid_tokens_stop_before_api_calls_and_curl_errors_are_redacted(self):
        self.ko_publish_fixture("a" * 40)
        for token in ("", " ", 'bad"token', "bad\\token", "bad token", "bad\ttoken", "bad\ntoken", "bad\x7ftoken"):
            result = self.run_ko_step("Publish Korean prerelease", **self.publish_env, GH_TOKEN=token)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Invalid GH_TOKEN", result.stderr)
            self.assertNotIn("bad", result.stdout + result.stderr)
        self.assertEqual(self.github_snapshot()["calls"], [])
        result = self.run_ko_step("Publish Korean prerelease", **self.publish_env, FAIL_UPLOAD=KO_ASSET)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("transfer failed", result.stderr)
        self.assertIn("upload refused", result.stderr)
        self.assertNotIn(KO_TEST_TOKEN, result.stdout + result.stderr)

    def test_ko_public_lookup_errors_stop_creation_and_existing_refs_decide_the_target(self):
        tag = self.ko_publish_fixture("a" * 40, "lookup")
        failed = self.publish_ko(False, FAIL_TAG_LOOKUP=tag)
        self.assertEqual(failed["refs"], {})
        self.assertEqual(failed["releases"], {})
        published = self.publish_ko(OTHER_TARGET="default-branch")
        self.assertFalse(published["releases"][tag]["draft"])
        self.assertEqual(published["refs"][tag], "a" * 40)
        other = self.ko_publish_fixture("b" * 40, "changed")
        rejected = self.publish_ko(False, OTHER_TARGET="changed-ref")
        self.assertEqual(rejected["releases"][other]["assets"], {})

    def test_ko_stale_list_cannot_duplicate_or_replace_an_existing_latest(self):
        first = self.ko_publish_fixture("a" * 40)
        before = self.publish_ko()
        latest = before["releases"][KO_LATEST]
        second = self.ko_publish_fixture("b" * 40)
        hidden = self.publish_ko(False, STALE_RELEASES="always", HIDE_PUBLIC=KO_LATEST)
        self.assertEqual(hidden["releases"][KO_LATEST], latest)
        self.assert_ko_rolling(hidden, first)
        after = self.publish_ko(STALE_RELEASES="always")
        self.assertEqual(after["releases"][KO_LATEST]["id"], latest["id"])
        self.assert_ko_rolling(after, second, latest["assets"][KO_INSTALLER])

    def test_ko_lost_create_and_publish_with_delayed_list_and_id(self):
        first = self.ko_publish_fixture("a" * 40)
        created = self.publish_ko(False, LOSE_RESPONSE="create")
        self.assertTrue(created["releases"][first]["draft"])
        hidden = self.publish_ko(False, STALE_RELEASES="always")
        self.assertEqual(hidden["releases"], created["releases"])
        self.restore_github(created)
        published = self.publish_ko(False, STALE_RELEASES="4", LOSE_RESPONSE="publish")
        self.assertEqual(published["stale_reads"], 4)
        self.assertFalse(published["releases"][first]["draft"])
        self.assertEqual(published["releases"][first]["id"], created["releases"][first]["id"])
        # Both release reads still say draft. A public archive or bootstrap DELETE would really succeed.
        uncertain = self.publish_ko(False, STALE_RELEASES="draft", HIDE_PUBLIC=first, CORRUPT=KO_ASSET)
        self.assertEqual(uncertain["releases"], published["releases"])
        initial = self.publish_ko(STALE_RELEASES="draft", LOSE_RESPONSE="clobber")
        self.assertEqual(initial["releases"][first], published["releases"][first])
        bootstrap = initial["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        second = self.ko_publish_fixture("b" * 40)
        advanced = self.publish_ko(STALE_RELEASES="draft", LOSE_RESPONSE="clobber")
        self.assert_ko_rolling(advanced, second, bootstrap)
        self.assertFalse(any("DELETE" in call for call in advanced["calls"]))

    def test_ko_starter_cleanup_in_drafts_and_staging_survives_lost_delete(self):
        first = self.ko_publish_fixture("a" * 40)
        failed = self.publish_ko(False, STARTER=KO_ASSET)
        self.assertEqual(failed["releases"][first]["assets"][KO_ASSET]["state"], "starter")
        deleted = self.publish_ko(False, LOSE_RESPONSE="clobber")
        self.assertNotIn(KO_ASSET, deleted["releases"][first]["assets"])
        bootstrap = self.publish_ko()["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        second = self.ko_publish_fixture("b" * 40)
        interrupted = self.publish_ko(False, STARTER=self.staged)
        starter = interrupted["releases"][KO_LATEST]["assets"][self.staged]
        self.assertEqual(starter["state"], "starter")
        self.assert_ko_rolling(interrupted, first, bootstrap)
        completed = self.publish_ko()
        self.assert_ko_rolling(completed, second, bootstrap)
        self.assertNotEqual(completed["releases"][KO_LATEST]["assets"][KO_MANIFEST]["id"], starter["id"])

    def test_ko_retry_resumes_a_hidden_draft_and_does_not_clobber_a_published_release(self):
        tag = self.ko_publish_fixture("a" * 40)
        failed = self.publish_ko(False, FAIL_UPLOAD="SHA256SUMS.txt")
        draft = failed["releases"][tag]
        published = self.publish_ko(STALE_RELEASES="once", STALE_ASSETS="1")
        self.assertEqual(published["stale_reads"], 1)
        self.assert_ko_rolling(published, tag)
        self.assertEqual(published["releases"][tag]["id"], draft["id"])
        self.assertEqual(published["releases"][tag]["assets"][KO_ASSET], draft["assets"][KO_ASSET])
        retried = self.publish_ko(STALE_RELEASES="draft")
        self.assertEqual(retried["releases"], published["releases"])
        second = self.ko_publish_fixture("b" * 40)
        bootstrap = published["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        self.assert_ko_rolling(self.publish_ko(STALE_ASSETS="1"), second, bootstrap)

    def test_ko_publish_rejects_invalid_write_responses_and_can_resume(self):
        tag = self.ko_publish_fixture("a" * 40)
        created = self.publish_ko(False, BAD_RESPONSE="create")
        self.assertEqual(created["releases"][tag]["assets"], {})
        uploaded = self.publish_ko(False, BAD_RESPONSE="upload")
        self.assertTrue(uploaded["releases"][tag]["draft"])
        self.assertEqual(set(uploaded["releases"][tag]["assets"]), {KO_ASSET})
        published = self.publish_ko(False, BAD_RESPONSE="publish")
        self.assertFalse(published["releases"][tag]["draft"])
        self.assertNotIn(KO_LATEST, published["refs"])
        notes = self.publish_ko(False, BAD_RESPONSE="notes")
        self.assert_ko_rolling(notes, tag)
        self.assert_ko_rolling(self.publish_ko(), tag)

    def test_ko_retry_never_deletes_a_promoted_manifest_still_listed_as_next(self):
        self.ko_publish_fixture("a" * 40)
        bootstrap = self.publish_ko()["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        tag = self.ko_publish_fixture("b" * 40)
        db = self.publish_ko(False, LOSE_RESPONSE="rename-" + self.staged)
        self.assert_ko_installable(db, tag, bootstrap)
        # The asset list still shows the names from before both renames, but the IDs are now live.
        old_names = {"previous-" + KO_MANIFEST: KO_MANIFEST, KO_MANIFEST: self.staged}
        db["before_rotation"] = [dict(a, name=old_names.get(name, name))
                                 for name, a in db["releases"][KO_LATEST]["assets"].items()]
        self.restore_github(db)
        blocked = self.run_ko_step("Publish Korean prerelease", **self.publish_env, PERSIST_STALE="1")
        self.assertNotEqual(blocked.returncode, 0)
        self.assertIn("Stale release asset names", blocked.stderr)
        self.assertEqual(self.github_snapshot()["releases"], db["releases"])
        self.restore_github(db)
        both_stale = self.publish_ko(False, STALE_METADATA="1", LOSE_RESPONSE="clobber")
        self.assertEqual(both_stale["releases"], db["releases"])
        self.assertFalse(any("DELETE" in call for call in both_stale["calls"][len(db["calls"]):]))
        self.restore_github(db)
        retried = self.publish_ko()
        self.assert_ko_rolling(retried, tag, bootstrap)
        self.assertEqual(retried["releases"][KO_LATEST]["assets"], db["releases"][KO_LATEST]["assets"])

    def test_ko_rollback_confirms_live_ids_when_either_rename_response_is_stale(self):
        first = self.ko_publish_fixture("a" * 40)
        initial = self.publish_ko()
        second = self.ko_publish_fixture("b" * 40)
        invalid = self.publish_ko(False, BAD_RENAME=KO_MANIFEST)
        self.assert_ko_rolling(invalid, first)
        pending = invalid["releases"][KO_LATEST]["assets"][self.staged]
        failed = self.publish_ko(False, FAIL_RENAME=self.staged, STALE_ROLLBACK=KO_MANIFEST)
        self.assert_ko_rolling(failed, first)
        self.assertEqual(failed["releases"][KO_LATEST]["assets"][self.staged], pending)
        promoted = self.publish_ko(False, LOSE_RESPONSE="rename-" + self.staged, STALE_ROLLBACK=self.staged)
        self.assert_ko_installable(promoted, second)
        self.assertEqual(promoted["releases"][KO_LATEST]["assets"][KO_MANIFEST]["id"], pending["id"])
        cancelled = self.github_snapshot(self.github.with_name("cancelled.json"))
        recovery = promoted["calls"][len(cancelled["calls"]):]
        self.assertFalse(any("--method" in call for call in recovery))
        # Even without a listed next/previous name, the old manifest's ID must be checked.
        promoted["before_rotation"] = list(initial["releases"][KO_LATEST]["assets"].values())
        self.restore_github(promoted)
        retried = self.publish_ko()
        self.assert_ko_rolling(retried, second)
        self.assertEqual(retried["releases"][KO_LATEST]["assets"], promoted["releases"][KO_LATEST]["assets"])

    def test_ko_non_head_retry_cannot_rotate_after_two_stale_lists_and_only_finishes_live_metadata(self):
        self.ko_publish_fixture("a" * 40)
        initial = self.publish_ko()
        second = self.ko_publish_fixture("b" * 40)
        live = self.publish_ko(False, LOSE_RESPONSE="rename-" + self.staged)
        self.assert_ko_installable(live, second)
        live["before_rotation"] = list(initial["releases"][KO_LATEST]["assets"].values())
        live["lag_count"] = 2
        self.restore_github(live)
        self.ko_publish_fixture("a" * 40, head="b" * 40)
        rejected = self.publish_ko(False)
        self.assertEqual(rejected["lag_count"], 0)
        self.assertEqual(rejected["refs"], live["refs"])
        self.assertEqual(rejected["releases"], live["releases"])
        self.assertFalse(any(call[0] == "curl" or "--method" in call for call in rejected["calls"][len(live["calls"]):]))
        self.ko_publish_fixture("b" * 40, head="c" * 40)
        changed_id = self.github_snapshot()
        changed_id["before_rotation"] = list(initial["releases"][KO_LATEST]["assets"].values())
        self.restore_github(changed_id)
        blocked = self.run_ko_step("Publish Korean prerelease", **self.publish_env, STALE_METADATA="1")
        self.assertNotEqual(blocked.returncode, 0)
        self.assertIn("Latest manifest ID changed", blocked.stderr)
        self.restore_github(rejected)
        changed = self.github_snapshot()
        changed["releases"][KO_LATEST]["assets"][KO_MANIFEST]["data"] += " "
        self.restore_github(changed)
        mismatch = self.publish_ko(False)
        self.assertEqual(mismatch["refs"], live["refs"])
        self.assertEqual(mismatch["releases"], changed["releases"])
        self.restore_github(rejected)
        completed = self.publish_ko()
        self.assert_ko_rolling(completed, second)
        writes = [call for call in completed["calls"][len(rejected["calls"]):] if call[0] == "curl" or "--method" in call]
        self.assertEqual([call[2] for call in writes], [
            f"repos/dielenol/herdr-app/git/refs/tags/{KO_LATEST}",
            f"repos/dielenol/herdr-app/releases/{live['releases'][KO_LATEST]['id']}",
        ])
        self.assertEqual(completed["releases"][KO_LATEST]["assets"], live["releases"][KO_LATEST]["assets"])

    def test_ko_head_moves_during_upload_and_conflicting_bootstrap_is_preserved(self):
        first = self.ko_publish_fixture("a" * 40)
        fixed = self.publish_ko(False, MOVE_HEAD=first)
        self.assertTrue(fixed["releases"][first]["draft"])
        self.assertNotIn(KO_LATEST, fixed["refs"])
        del fixed["head"]
        self.restore_github(fixed)
        rolling = self.publish_ko(False, MOVE_HEAD=KO_LATEST)
        self.assertTrue(rolling["releases"][KO_LATEST]["draft"])
        del rolling["head"]
        self.restore_github(rolling)
        conflicting = self.github_snapshot()
        conflicting["releases"][KO_LATEST]["assets"][KO_INSTALLER]["data"] = "another installer"
        self.restore_github(conflicting)
        blocked = self.publish_ko(False)
        self.assertEqual(blocked["releases"], conflicting["releases"])
        self.restore_github(rolling)
        bootstrap = self.publish_ko()["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        self.ko_publish_fixture("b" * 40)
        staged = self.publish_ko(False, MOVE_HEAD=KO_LATEST)
        self.assertIn(self.staged, staged["releases"][KO_LATEST]["assets"])
        self.assert_ko_rolling(staged, first, bootstrap)

    def test_ko_publish_new_release_then_roll_forward_and_reuse_a_published_commit(self):
        first = self.ko_publish_fixture("a" * 40)
        db = self.publish_ko()
        self.assert_ko_rolling(db, first)
        original = db["releases"][first]
        bootstrap = db["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        second = self.ko_publish_fixture("b" * 40)
        db = self.publish_ko()
        self.assertNotEqual(bootstrap["data"], db["releases"][second]["assets"][KO_INSTALLER]["data"])
        self.assert_ko_rolling(db, second, bootstrap)
        self.assertEqual(db["releases"][first], original)
        self.assert_ko_rolling(self.publish_ko(BRANCH_HEAD="c" * 40), second, bootstrap)

    def test_ko_publish_upload_and_rename_failures_leave_a_working_pointer(self):
        first = self.ko_publish_fixture("a" * 40)
        self.publish_ko()
        second = self.ko_publish_fixture("b" * 40)
        db = self.publish_ko(False, FAIL_UPLOAD="SHA256SUMS.txt")
        self.assertTrue(db["releases"][second]["draft"])
        self.assertIn(KO_ASSET, db["releases"][second]["assets"])
        self.assert_ko_rolling(db, first)
        db = self.publish_ko(False, CORRUPT=KO_ASSET)
        self.assertTrue(db["releases"][second]["draft"])
        self.assert_ko_rolling(db, first)
        db = self.publish_ko(False, FAIL_UPLOAD=self.staged)
        self.assertFalse(db["releases"][second]["draft"])
        self.assert_ko_rolling(db, first)
        for name in (KO_MANIFEST, self.staged):
            db = self.publish_ko(False, FAIL_RENAME=name)
            self.assert_ko_rolling(db, first)
        self.assert_ko_rolling(self.publish_ko(), second)

    def test_ko_new_install_survives_lost_responses_cancellation_and_retry(self):
        self.ko_publish_fixture("a" * 40)
        bootstrap = self.publish_ko()["releases"][KO_LATEST]["assets"][KO_INSTALLER]
        second = self.ko_publish_fixture("b" * 40)
        self.publish_ko()
        third = self.ko_publish_fixture("c" * 40)
        # Start each attempt with B public, A as the fallback, and C already immutable.
        self.publish_ko(False, FAIL_UPLOAD=self.staged)
        before = self.github.read_bytes()
        cancelled = self.github.with_name("cancelled.json")
        for step, served in (("stage", second), ("delete-previous", second), ("rename-" + KO_MANIFEST, second),
                             ("rename-" + self.staged, third), ("ref", third), ("notes", third)):
            with self.subTest(step=step):
                self.github.write_bytes(before)
                failed = self.publish_ko(False, LOSE_RESPONSE=step)
                stopped = self.github_snapshot(cancelled)
                cancelled.unlink()
                self.assert_ko_installable(stopped, served, bootstrap)
                self.assert_ko_installable(failed, served, bootstrap)
                self.assertIn(KO_MANIFEST, failed["releases"][KO_LATEST]["assets"])
                self.assert_ko_rolling(self.publish_ko(), third, bootstrap)
                if stopped["releases"] != failed["releases"]:
                    self.restore_github(stopped)
                    self.assert_ko_rolling(self.publish_ko(), third, bootstrap)

    def test_ko_cannot_replay_an_old_build_over_latest(self):
        self.ko_publish_fixture("a" * 40)
        self.publish_ko()
        third = self.ko_publish_fixture("c" * 40)
        current = self.publish_ko()
        self.ko_publish_fixture("a" * 40, head="c" * 40)
        rejected = self.publish_ko(False)
        self.assertEqual(rejected["refs"], current["refs"])
        self.assertEqual(rejected["releases"], current["releases"])
        tag = self.ko_publish_fixture("a" * 40, "custom", head="c" * 40)
        explicit = self.publish_ko()
        self.assertFalse(explicit["releases"][tag]["draft"])
        self.assert_ko_rolling(explicit, third)
        self.assertEqual(explicit["releases"][KO_LATEST], current["releases"][KO_LATEST])

    def test_ko_stale_tag_cannot_undo_a_promoted_manifest(self):
        self.ko_publish_fixture("a" * 40)
        self.publish_ko()
        third = self.ko_publish_fixture("c" * 40)
        interrupted = self.publish_ko(False, LOSE_RESPONSE="rename-" + self.staged)
        self.assertEqual(interrupted["refs"][KO_LATEST], "a" * 40)
        self.assert_ko_installable(interrupted, third)
        self.ko_publish_fixture("a" * 40, head="c" * 40)
        rejected = self.publish_ko(False)
        self.assertEqual(rejected["refs"], interrupted["refs"])
        self.assertEqual(rejected["releases"], interrupted["releases"])

    def test_ko_publish_suffix_is_immutable_and_never_moves_latest(self):
        tag = self.ko_publish_fixture("a" * 40, "custom")
        first = self.publish_ko()
        self.assertNotIn(KO_LATEST, first["refs"])
        self.assertFalse(first["releases"][tag]["draft"])
        self.ko_publish_fixture("b" * 40, "custom")
        second = self.publish_ko(False)
        self.assertEqual(first["refs"], second["refs"])
        self.assertEqual(first["releases"], second["releases"])

    def test_ko_publish_rejects_master_and_untrusted_artifacts_before_api_calls(self):
        self.ko_publish_fixture("b" * 40)
        for override in [dict(GITHUB_REF="refs/heads/master"), dict(GITHUB_TRIGGERING_ACTOR="other"),
                         dict(GITHUB_REPOSITORY="other/herdr-app"), dict(TAG_SUFFIX="latest")]:
            self.assertEqual(self.publish_ko(False, **override)["calls"], [])
        manifest = self.dist / KO_MANIFEST
        good = json.loads(manifest.read_text())
        for key in ("commit", "target", "sha256", "asset", "release_tag", "url"):
            with self.subTest(key=key):
                manifest.write_text(json.dumps(dict(good, **{key: "wrong"})))
                self.assertEqual(self.publish_ko(False)["calls"], [])
        manifest.write_text(json.dumps(good))
        for name in ("SHA256SUMS.txt", KO_ASSET):
            path = self.dist / name
            saved = path.read_bytes()
            path.write_bytes(b"tamper")
            self.assertEqual(self.publish_ko(False)["calls"], [])
            path.write_bytes(saved)

    def test_ko_installer_windows_compatibility_and_ordering(self):
        script = (ROOT / "scripts/install-windows-ko.ps1").read_text(encoding="ascii")
        self.assertIn('[string]$Tag = "ko-win-latest"', script)
        self.assertIn("https://github.com/dielenol/herdr-app/releases/download", script)
        self.assertIn(KO_ASSET, script)
        self.assertIn('[Security.Cryptography.SHA256]::Create()', script)
        self.assertNotIn("Get-FileHash", script)
        self.assertIn(r'Join-Path $env:SystemRoot "System32\tar.exe"', script)
        self.assertNotRegex(script, r"(?im)^\s*(?:& )?tar(?:\.exe)?\s")
        self.assertIn("https://releases.herdr.dev/core/install.ps1", script)
        self.assertIn("Invoke-RestMethod -UseBasicParsing", script)
        self.assertIn("-bor [Net.SecurityProtocolType]::Tls12", script)
        self.assertNotIn("Remove-Item -LiteralPath $backup -Recurse", script)
        self.assertNotIn("Stop-Process", script)
        self.assertIn("DoNotExpandEnvironmentNames", script)
        self.assertIn("RegistryValueKind]::ExpandString", script)
        self.assertIn('GetFolderPath("Programs")) "Herdr.lnk"', script)
        self.assertIn(r'Join-Path $env:LOCALAPPDATA "Programs\herdr-app"', script)
        self.assertLess(script.index("Get-HerdrKoHash $archive"), script.index("Expand-HerdrKoArchive $archive"))
        self.assertLess(script.index("if (!$SkipCore)"), script.index("Install-HerdrKoFiles (Join-Path"))
        self.assertLess(script.index("if ($MyInvocation.InvocationName -eq '.')"), script.index("Install-HerdrKo $Tag"))
        workflow = KO_WORKFLOW.read_text()
        packaged = workflow.split("name: Package and verify Windows app", 1)[1].split("uses: actions/upload-artifact", 1)[0]
        for shell in ("powershell", "pwsh"):
            self.assertIn(f"shell: {shell}\n        run: ./scripts/test-install-windows-ko.ps1", workflow)
            self.assertIn(f"if: inputs.run_tests\n        shell: {shell}\n        run: ./scripts/test-install-windows-ko.ps1 -Packaged", packaged)


if __name__ == "__main__":
    unittest.main()
