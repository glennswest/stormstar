#!/usr/bin/python3
"""stormstar's test container: `/test short|medium|long`.

Starts a stormstar of its own, uploads packages, promotes them, and installs
them with dnf from the channel into an empty root for x86_64 and for aarch64.
The development channels (dev and stable, x86_64) are each installed from too.
Prints one JSON object a test (stormcentral docs/test-standard.md).
"""

import functools
import hashlib
import http.server
import io
import json
import os
import pathlib
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
STORMSTAR = os.environ.get("STORMSTAR_BIN", "/usr/local/bin/stormstar")
STORMDNF = os.environ.get("STORMDNF_BIN", "/usr/local/bin/stormdnf")
RPMS = pathlib.Path(os.environ.get("STORMSTAR_RPMS", "/rpms"))
COMMIT = "0123456789abcdef0123456789abcdef01234567"
ARCHES = ("x86_64", "aarch64")
CHANNEL = "storm-rust"
DEV_CHANNELS = ("stormkernel", "stormdesk", "sqlair", "baseos", "appstream", "benchmark")


class Infrastructure(Exception):
    """The test could not run: exit 2, never a pass or a fail."""


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def run(*argv, ok=True, **kw):
    done = subprocess.run([str(a) for a in argv], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, **kw)
    if ok and done.returncode != 0:
        raise AssertionError(f"{' '.join(str(a) for a in argv)}: exit {done.returncode}\n{done.stdout[-3000:]}")
    return done


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    def __init__(self, work, extra=()):
        self.work = work
        self.port, self.tls_port = free_port(), free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.process = None
        self.tokens = {}
        hashes = {}
        for name, right in (("ci", "upload,groups"), ("release", "promote")):
            done = subprocess.run(
                [STORMSTAR, "token", "--name", name, "--can", right], capture_output=True, text=True, check=True
            )
            path = work / f"{name}.token"
            path.write_text(done.stdout)
            self.tokens[name] = path
            hashes[name] = (right, hashlib.sha256(done.stdout.strip().encode()).hexdigest())
        self.ca = work / "tls.crt"
        run(
            "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes",
            "-days", "2", "-subj", "/CN=stormstar-test", "-addext", "subjectAltName=IP:127.0.0.1",
            "-addext", "basicConstraints=critical,CA:FALSE",
            "-keyout", work / "tls.key", "-out", self.ca,
        )
        config = [
            f'listen = "127.0.0.1:{self.port}"',
            f'data_dir = "{work}/data"',
            "[tls]",
            f'listen = "127.0.0.1:{self.tls_port}"',
            f'cert = "{self.ca}"',
            f'key = "{work}/tls.key"',
            "[[channels]]",
            f'name = "{CHANNEL}"',
        ]
        for name in DEV_CHANNELS:
            config += [
                "[[channels]]", f'name = "{name}"', 'arches = ["x86_64"]', 'streams = ["dev", "stable"]',
                "keep_builds = 1", "key_bits = 2048",
            ]
        for name, (right, digest) in hashes.items():
            config += ["[[tokens]]", f'name = "{name}"', f'sha256 = "{digest}"', f"can = {json.dumps(right.split(','))}"]
        config += extra
        self.config = work / "stormstar.toml"
        self.config.write_text("\n".join(config) + "\n")

    def start(self):
        self.log = open(self.work / "stormstar.log", "ab")
        self.process = subprocess.Popen(
            [STORMSTAR, "--config", str(self.config), "serve"], stdout=self.log, stderr=subprocess.STDOUT
        )
        # The first start makes a key for each channel, one of 4096 bits.
        for _ in range(900):
            if self.process.poll() is not None:
                raise AssertionError("stormstar exited: " + (self.work / "stormstar.log").read_text()[-2000:])
            try:
                self.get("/api/v1/health")
                return
            except (urllib.error.URLError, ConnectionError):
                time.sleep(0.1)
        raise AssertionError("stormstar did not answer in 90 s")

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(20)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
                raise AssertionError("stormstar did not stop on SIGTERM in 20 s")
        self.log.close()

    def get(self, path):
        with urllib.request.urlopen(self.url + path, timeout=60) as r:
            return r.read()

    def status(self, path, data=None, token=None):
        request = urllib.request.Request(self.url + path, data=data)
        if token:
            request.add_header("Authorization", "Bearer " + self.tokens[token].read_text().strip())
        try:
            with urllib.request.urlopen(request, timeout=60) as r:
                return r.status
        except urllib.error.HTTPError as e:
            return e.code

    def cli(self, *argv, token=None, ok=True, tls=True):
        url = f"https://127.0.0.1:{self.tls_port}" if tls else self.url
        command = [STORMSTAR, "channel", "--url", url, "--ca-file", self.ca]
        if token:
            command += ["--token-file", self.tokens[token]]
        return run(*command, *argv, ok=ok)

    def upload(self, *names, channel=CHANNEL):
        files = [RPMS / n for n in names]
        return self.cli(
            "upload", channel, *files, "--source-repo", "glennswest/stormstar", "--source-commit", COMMIT,
            token="ci",
        )

    def promote(self, to, *more, channel=CHANNEL):
        return self.cli("promote", channel, "--to", to, *more, token="release")


class Root:
    """An empty installation root whose only repository is the channel."""

    def __init__(self, server, arch, env="prod", channel=CHANNEL, repo=None):
        self.arch = arch
        self.path = pathlib.Path(tempfile.mkdtemp(prefix=f"root-{arch}-", dir=server.work))
        repos = self.path / "etc/yum.repos.d"
        repos.mkdir(parents=True)
        (repos / f"{channel}.repo").write_bytes(server.get(repo or f"/channels/{channel}/{env}.repo"))

    def dnf(self, *argv, ok=True):
        return run(
            "dnf5", "-y", f"--installroot={self.path}", "--releasever=44", f"--forcearch={self.arch}",
            f"--setopt=cachedir={self.path}/var/cache/libdnf5", "--setopt=install_weak_deps=False",
            *argv, ok=ok,
        )

    def installed(self, name):
        done = run("rpm", "--root", self.path, "-q", "--qf", "%{VERSION} %{ARCH} %{SIGPGP:pgpsig}%{RSAHEADER:pgpsig}", name, ok=False)
        return done.stdout.strip() if done.returncode == 0 else None

    def version_file(self):
        return (self.path / "usr/share/storm-demo/version").read_text().split()


def storm_roots(work):
    """Where stormdnf's roots are: it installs only on ext4 and on an overlay,
    so on anything else an overlay is mounted. In a container / is one."""
    path = work / "stormdnf"
    path.mkdir(exist_ok=True)
    if run("stat", "-f", "-c", "%T", path).stdout.strip() not in ("ext2/ext3", "overlayfs"):
        layers = [work / f"stormdnf-{name}" for name in ("lower", "upper", "work")]
        for layer in layers:
            layer.mkdir()
        lower, upper, inner = layers
        run("mount", "-t", "overlay", "overlay", "-o", f"userxattr,lowerdir={lower},upperdir={upper},workdir={inner}", path)
    return path


class StormRoot:
    """The same for stormdnf, set up as Lite's storm-repos sets it up: over
    TLS, with the channel's key and the CA as files of the root."""

    def __init__(self, server, env, channel, key_of=None):
        self.path = pathlib.Path(tempfile.mkdtemp(prefix="stormroot-", dir=storm_roots(server.work)))
        repos, keys = self.path / "etc/yum.repos.d", self.path / "etc/pki/rpm-gpg"
        repos.mkdir(parents=True)
        keys.mkdir(parents=True)
        key = key_of or channel
        (keys / f"RPM-GPG-KEY-{channel}").write_bytes(server.get(f"/channels/{key}/RPM-GPG-KEY-{key}"))
        shutil.copy(server.ca, keys / "ca.crt")
        lines = []
        for line in server.get(f"/channels/{channel}/{env}.repo").decode().splitlines():
            if line.startswith("gpgkey="):
                line = f"gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-{channel}\nsslcacert=/etc/pki/rpm-gpg/ca.crt"
            lines.append(line.replace(server.url, f"https://127.0.0.1:{server.tls_port}"))
        text = "\n".join(lines) + "\n"
        check("repo_gpgcheck=1" in text and "baseurl=https://" in text, text)
        (repos / f"{channel}.repo").write_text(text)

    def run(self, *argv, ok=True):
        return run(STORMDNF, "--root", self.path, "--releasever", "44", "--arch", "x86_64", *argv, ok=ok)

    def version(self, name="storm-demo"):
        path = self.path / "usr/share" / name / "version"
        return path.read_text().split()[0] if path.exists() else None


def fingerprint(server, channel=CHANNEL):
    return json.loads(server.get(f"/api/v1/channels/{channel}"))["signing_key"]


# ── short ───────────────────────────────────────────────────────────


def test_upload_and_promote(s, state):
    s.upload(*(f"storm-demo-1.0.0-1.{a}.rpm" for a in ARCHES), "storm-demo-host-1.0.0-1.noarch.rpm")
    for arch in ARCHES:
        check(s.status(f"/channels/{CHANNEL}/prod/{arch}/repodata/repomd.xml") == 404, "prod before promotion")
        library = json.loads(s.get(f"/api/v1/channels/{CHANNEL}"))
        check(all(a["latest_version"] == 2 for a in library["arches"]), f"not one version for one build: {library}")
    s.promote("test")
    s.promote("prod")
    for arch in ARCHES:
        packages = json.loads(s.get(f"/api/v1/channels/{CHANNEL}/packages/prod/{arch}"))
        check(sorted(p["name"] for p in packages) == ["storm-demo", "storm-demo-host"], packages)
        check(all(p["source_commit"] == COMMIT for p in packages), packages)


def dnf_install(arch):
    def test(s, state):
        root = state[arch] = Root(s, arch)
        root.dnf("install", "storm-demo", "storm-demo-host")
        check(root.version_file() == ["1.0.0", arch], root.version_file())
        for name in ("storm-demo", "storm-demo-host"):
            found = root.installed(name)
            check(found and found.startswith("1.0.0 "), f"{name}: {found}")
            check(fingerprint(s)[-16:] in found, f"{name} is not signed by the channel's key: {found}")

    test.__name__ = f"dnf_install_{arch}"
    return test


def dnf_dev_and_stable(channel):
    """An upload is installable from dev at once, from stable once promoted."""

    def test(s, state):
        s.upload("storm-demo-1.0.0-1.x86_64.rpm", channel=channel)
        dev = Root(s, "x86_64", "dev", channel)
        dev.dnf("install", "storm-demo")
        check(dev.version_file() == ["1.0.0", "x86_64"], dev.version_file())
        found = dev.installed("storm-demo")
        check(fingerprint(s, channel)[-16:] in found, f"not signed by {channel}'s key: {found}")
        storm = StormRoot(s, "dev", channel)
        storm.run("install", "storm-demo")
        check(storm.version() == "1.0.0", f"stormdnf from dev: {storm.version()}")
        other = StormRoot(s, "dev", channel, key_of=CHANNEL)
        refused = other.run("install", "storm-demo", ok=False)
        check(refused.returncode != 0 and "signature" in refused.stdout and other.version() is None,
              f"stormdnf with another channel's key: {refused.stdout}")
        check(s.status(f"/channels/{channel}/stable/x86_64/repodata/repomd.xml") == 404, "stable before promotion")
        s.promote("stable", channel=channel)
        s.upload("storm-demo-1.1.0-1.x86_64.rpm", channel=channel)
        dev.dnf("--refresh", "upgrade")
        check(dev.version_file()[0] == "1.1.0", dev.version_file())
        storm.run("upgrade")
        check(storm.version() == "1.1.0", f"stormdnf's upgrade from dev: {storm.version()}")
        held = json.loads(s.get(f"/api/v1/channels/{channel}/packages/dev/x86_64"))
        check([p["version"] for p in held] == ["1.1.0"], f"dev keeps more than one build: {held}")
        stable = Root(s, "x86_64", "stable", channel)
        stable.dnf("install", "storm-demo")
        check(stable.version_file()[0] == "1.0.0", stable.version_file())
        storm = StormRoot(s, "stable", channel)
        storm.run("install", "storm-demo")
        check(storm.version() == "1.0.0", f"stormdnf from stable: {storm.version()}")

    test.__name__ = f"dnf_dev_and_stable_{channel}"
    return test


def dnf_groups(channel):
    """A group, and an environment of it, install into an empty root, as an image is composed. Runs after
    dnf_dev_and_stable: dev has storm-demo 1.1.0, stable 1.0.0."""

    def test(s, state):
        comps = s.work / f"{channel}-comps.xml"
        comps.write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n<comps>\n  <group>\n    <id>core</id>\n'
            "    <name>Core</name>\n    <description>What boots</description>\n    <default>true</default>\n"
            "    <uservisible>true</uservisible>\n    <packagelist>\n"
            '      <packagereq type="mandatory">storm-demo</packagereq>\n'
            '      <packagereq type="mandatory">storm-demo-host</packagereq>\n'
            "    </packagelist>\n  </group>\n  <environment>\n    <id>minimal-environment</id>\n"
            "    <name>Minimal Install</name>\n    <description>The base alone</description>\n"
            "    <grouplist>\n      <groupid>core</groupid>\n    </grouplist>\n  </environment>\n</comps>\n"
        )
        source = ("--source-repo", "glennswest/stormstar", "--source-commit", COMMIT)
        answer = json.loads(s.cli("groups", channel, comps, *source, token="ci").stdout)
        check(answer["not_in_channel"] == ["storm-demo-host"], answer)
        # A build after it keeps the groups.
        s.upload("storm-demo-host-1.0.0-1.noarch.rpm", channel=channel)
        dev = Root(s, "x86_64", "dev", channel)
        dev.dnf("install", "@core")
        for name in ("storm-demo", "storm-demo-host"):
            found = dev.installed(name)
            check(found and fingerprint(s, channel)[-16:] in found, f"{name}: {found}")
        stable = Root(s, "x86_64", "stable", channel)
        stable.dnf("install", "@core", ok=False)
        check(stable.installed("storm-demo") is None, "a group reached stable without a promotion")
        s.promote("stable", channel=channel)
        stable.dnf("--refresh", "install", "@minimal-environment")
        check(stable.version_file()[0] == "1.1.0" and stable.installed("storm-demo-host"), "not the group's packages")
        for env, group in (("dev", "@core"), ("stable", "@minimal-environment")):
            storm = StormRoot(s, env, channel)
            storm.run("install", group)
            check(storm.version() == "1.1.0" and storm.version("storm-demo-host"), f"stormdnf {group} from {env}")
        # An image's root, as stormcos-lite makes it: a lock, then exactly that.
        config = StormRoot(s, "stable", channel).path
        ids = [l[1:-1] for l in (config / f"etc/yum.repos.d/{channel}.repo").read_text().splitlines() if l.startswith("[")]
        blueprint = s.work / f"{channel}-image.toml"
        blueprint.write_text(
            f'name = "image"\nconfig = "{config}"\nrepositories = {json.dumps(ids)}\n'
            'groups = ["minimal-environment"]\nreleasever = "44"\narch = "x86_64"\n'
        )
        image = pathlib.Path(tempfile.mkdtemp(prefix="image-", dir=s.work))
        run(STORMDNF, "lock", blueprint)
        run(STORMDNF, "--installroot", image, "compose", blueprint)
        found = (image / "usr/share/storm-demo/version").read_text()
        check(found.startswith("1.1.0"), f"composed storm-demo: {found}")
        check((image / "usr/share/storm-demo-host/version").exists(), "composed without storm-demo-host")

    test.__name__ = f"dnf_groups_{channel}"
    return test


# ── medium ──────────────────────────────────────────────────────────


def dnf_upgrade(arch):
    def test(s, state):
        root = state[arch]
        if "1.1.0" not in s.get(f"/api/v1/channels/{CHANNEL}/packages/library/{arch}").decode():
            s.upload(*(f"storm-demo-1.1.0-1.{a}.rpm" for a in ARCHES), "storm-demo-host-1.1.0-1.noarch.rpm")
        root.dnf("--refresh", "upgrade")
        check(root.version_file()[0] == "1.0.0", "an upload reached prod without a promotion")
        s.promote("test", "--arch", arch)
        s.promote("prod", "--arch", arch)
        root.dnf("--refresh", "upgrade")
        check(root.version_file() == ["1.1.0", arch], root.version_file())

    test.__name__ = f"dnf_upgrade_{arch}"
    return test


def test_back_out(s, state):
    before = json.loads(s.get(f"/api/v1/channels/{CHANNEL}"))["arches"][0]
    prod = next(e for e in before["environments"] if e["environment"] == "prod")
    check(prod["version"] == 3, before)
    # Version 1 is empty, 2 is the 1.0.0 build and 3 the 1.1.0 one.
    s.promote("prod", "--arch", "x86_64", "--version", 2)
    fresh = Root(s, "x86_64")
    fresh.dnf("install", "storm-demo")
    check(fresh.version_file() == ["1.0.0", "x86_64"], fresh.version_file())
    s.promote("prod", "--arch", "x86_64")
    again = Root(s, "x86_64")
    again.dnf("install", "storm-demo")
    check(again.version_file() == ["1.1.0", "x86_64"], again.version_file())


def test_refusals(s, state):
    rpm = (RPMS / "storm-demo-1.0.0-1.x86_64.rpm").read_bytes()
    query = urllib.parse.urlencode(
        {"sha256": hashlib.sha256(rpm).hexdigest(), "source_repo": "a/b", "source_commit": COMMIT.replace("0", "f")}
    )
    path = f"/api/v1/channels/{CHANNEL}/packages?{query}"
    check(s.status(path, rpm) == 401, "an upload without a token")
    check(s.status(path, rpm, "release") == 403, "an upload with a promotion token")
    check(s.status(path, rpm + b"x", "ci") == 400, "an upload whose sha256 is wrong")
    check(s.status(path, rpm, "ci") == 409, "the same package from another commit")
    done = s.cli("promote", CHANNEL, "--to", "prod", token="ci", ok=False)
    check(done.returncode != 0 and "403" in done.stdout, done.stdout)


def tampered_mirror(s, mutate):
    """The prod repository as a mirror would hold it, changed by `mutate`."""
    tree = pathlib.Path(tempfile.mkdtemp(prefix="mirror-", dir=s.work))
    with tarfile.open(fileobj=io.BytesIO(s.get(f"/api/v1/channels/{CHANNEL}/export/prod/x86_64"))) as tar:
        tar.extractall(tree, filter="data")
    repo = tree / CHANNEL / "x86_64"
    mutate(repo)
    root = Root(s, "x86_64")
    (root.path / f"etc/yum.repos.d/{CHANNEL}.repo").write_text(
        f"[mirror]\nname=mirror\nbaseurl=file://{repo}\nenabled=1\ngpgcheck=1\nrepo_gpgcheck=1\n"
        f"gpgkey=file://{repo}/RPM-GPG-KEY-{CHANNEL}\n"
    )
    return root


def test_export_is_a_whole_repository(s, state):
    root = tampered_mirror(s, lambda repo: None)
    root.dnf("install", "storm-demo", "storm-demo-host")
    check(root.installed("storm-demo") is not None, "not installed from the export")


def test_mirror(s, state):
    """A second stormstar mirrors what the first exported, as if it were a
    distribution: its base installs without the upstream, another package once
    it was asked for."""
    tree = pathlib.Path(tempfile.mkdtemp(prefix="upstream-", dir=s.work))
    with tarfile.open(fileobj=io.BytesIO(s.get(f"/api/v1/channels/{CHANNEL}/export/prod/x86_64"))) as tar:
        tar.extractall(tree, filter="data")
    key = (tree / CHANNEL / "x86_64" / f"RPM-GPG-KEY-{CHANNEL}").read_text()

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    upstream = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=tree))
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    work = s.work / "mirror"
    work.mkdir()
    mirror = Server(work, [
        "[[mirrors]]", 'name = "demo"', 'arches = ["x86_64"]', 'packages = ["storm-demo"]',
        f"gpg_key = {json.dumps(key)}",
        "[[mirrors.repos]]", 'name = "demo"',
        f'url = "http://127.0.0.1:{upstream.server_address[1]}/{CHANNEL}/$basearch/"',
    ])
    try:
        mirror.start()
        for _ in range(300):
            now = json.loads(mirror.get("/api/v1/mirrors"))[0]["arches"][0]
            if now["synced_at"]:
                break
            check(not now["error"], now)
            time.sleep(0.1)
        check(now["synced_at"] and now["base"]["packages"] == 1, now)

        def root():
            return Root(mirror, "x86_64", channel="demo", repo="/mirrors/demo.repo")

        upstream.shutdown()
        upstream.server_close()
        offline = root()
        offline.dnf("install", "storm-demo")
        found = offline.installed("storm-demo")
        check(found and fingerprint(s)[-16:] in found, f"not the distribution's own signature: {found}")
        check(offline.dnf("install", "storm-demo-host", ok=False).returncode != 0, "installed what is not here")

        again = http.server.ThreadingHTTPServer(upstream.server_address, functools.partial(Quiet, directory=tree))
        threading.Thread(target=again.serve_forever, daemon=True).start()
        root().dnf("install", "storm-demo-host")
        again.shutdown()
        again.server_close()
        last = root()
        last.dnf("install", "storm-demo", "storm-demo-host")
        check(last.installed("storm-demo-host"), "a package asked for once is not here")
    finally:
        mirror.stop()


def test_changed_metadata_is_refused(s, state):
    def mutate(repo):
        path = repo / "repodata/repomd.xml"
        path.write_text(path.read_text().replace("<revision>", "<revision>9"))

    root = tampered_mirror(s, mutate)
    done = root.dnf("install", "storm-demo", ok=False)
    check(done.returncode != 0 and root.installed("storm-demo") is None, "installed from changed metadata")


def test_changed_package_is_refused(s, state):
    def mutate(repo):
        for path in repo.glob("Packages/s/storm-demo-[0-9]*.rpm"):
            data = bytearray(path.read_bytes())
            data[-1] ^= 1
            path.write_bytes(data)

    root = tampered_mirror(s, mutate)
    done = root.dnf("install", "storm-demo", ok=False)
    check(done.returncode != 0 and root.installed("storm-demo") is None, "installed a changed package")


def test_restart(s, state):
    key, channel = fingerprint(s), s.get(f"/api/v1/channels/{CHANNEL}")
    s.stop()
    s.start()
    check(fingerprint(s) == key, "the key changed over a restart")
    check(s.get(f"/api/v1/channels/{CHANNEL}") == channel, "the channel changed over a restart")
    root = Root(s, "x86_64")
    root.dnf("install", "storm-demo")


# ── long ────────────────────────────────────────────────────────────


def test_waves(s, state):
    """Installs on both architectures until the time is up: none slower by far
    than the first, and no growth in the server's memory or open files."""

    def residue():
        proc = pathlib.Path(f"/proc/{s.process.pid}")
        rss = next(int(l.split()[1]) for l in (proc / "status").read_text().splitlines() if l.startswith("VmRSS"))
        return rss, len(list((proc / "fd").iterdir()))

    end = time.monotonic() + int(os.environ.get("STORM_TIMEOUT", "28800")) * 0.9
    waves = []
    while time.monotonic() < end and len(waves) < int(os.environ.get("STORMSTAR_WAVES", "100000")):
        start = time.monotonic()
        for arch in ARCHES:
            root = Root(s, arch)
            root.dnf("install", "storm-demo", "storm-demo-host")
            shutil.rmtree(root.path)
            s.get(f"/api/v1/channels/{CHANNEL}/export/prod/{arch}")
        waves.append((time.monotonic() - start, *residue()))
        if len(waves) % 50 == 1:
            print(json.dumps({"wave": len(waves), "secs": round(waves[-1][0], 2), "rss_kb": waves[-1][1], "fds": waves[-1][2]}), flush=True)
    check(len(waves) >= 2, "no time for two waves")
    # The second is the first with every cache warm.
    warm, last = waves[1], waves[-1]
    check(last[0] < warm[0] * 3 + 5, f"the last wave took {last[0]:.1f} s, the second {warm[0]:.1f} s")
    check(last[1] < warm[1] * 2 + 65536, f"memory grew from {warm[1]} to {last[1]} kB")
    check(last[2] <= warm[2] + 8, f"open files grew from {warm[2]} to {last[2]}")


SHORT = [test_upload_and_promote, *(dnf_install(a) for a in ARCHES), *(dnf_dev_and_stable(c) for c in DEV_CHANNELS),
         *(dnf_groups(c) for c in ("stormkernel", "baseos"))]
MEDIUM = SHORT + [
    *(dnf_upgrade(a) for a in ARCHES),
    test_back_out,
    test_refusals,
    test_export_is_a_whole_repository,
    test_mirror,
    test_changed_metadata_is_refused,
    test_changed_package_is_refused,
    test_restart,
]
SUITES = {"short": SHORT, "medium": MEDIUM, "long": SHORT + [test_waves]}


def main():
    suite = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("STORM_SUITE", "short")
    if suite not in SUITES:
        print(f"usage: {sys.argv[0]} short|medium|long", file=sys.stderr)
        return 2
    count = {"pass": 0, "fail": 0, "skip": 0}

    def report(name, status, start, detail=""):
        count[status] += 1
        ms = int((time.monotonic() - start) * 1000)
        print(json.dumps({"test": name, "status": status, "ms": ms, "detail": str(detail)[:3000]}), flush=True)

    work = pathlib.Path(tempfile.mkdtemp(prefix="stormstar-test-"))
    server = None
    try:
        for tool in ("dnf5", "rpm", "openssl", STORMDNF):
            if not shutil.which(tool):
                raise Infrastructure(f"{tool} is missing")
        if not any(RPMS.glob("*.rpm")):
            raise Infrastructure(f"no packages in {RPMS}")
        start = time.monotonic()
        try:
            server = Server(work)
            server.start()
            report("start", "pass", start)
        except Exception as e:
            report("start", "fail", start, e)
            return 1
        state = {}
        for test in SUITES[suite]:
            name = test.__name__.removeprefix("test_").replace("_", "-")
            start = time.monotonic()
            try:
                test(server, state)
                report(name, "pass", start)
            except Exception as e:
                report(name, "fail", start, f"{type(e).__name__}: {e}")
        start = time.monotonic()
        try:
            server.stop()
            report("stop", "pass", start)
        except Exception as e:
            report("stop", "fail", start, e)
        return 1 if count["fail"] else 0
    except Infrastructure as e:
        print(json.dumps({"error": str(e)}), flush=True)
        return 2
    finally:
        results = os.environ.get("STORM_RESULTS")
        if server:
            if server.process and server.process.poll() is None:
                server.process.kill()
            log = work / "stormstar.log"
            if results and log.exists() and os.path.isdir(results):
                shutil.copy(log, results)
        if os.path.ismount(work / "stormdnf"):
            subprocess.run(["umount", work / "stormdnf"], check=False)
        shutil.rmtree(work, ignore_errors=True)
        print(json.dumps({"summary": count}), flush=True)


if __name__ == "__main__":
    sys.exit(main())
