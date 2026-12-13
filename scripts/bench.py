#!/usr/bin/env python3
"""Times ci-setup against the same work one after another, from a server on this machine.

    scripts/bench.py --deps ~/some-project/target [--rounds 5] [--connection-mb 25 --delay-ms 20]

The toolchain is the pinned one's `bin` and `lib`, for this host only; --deps is any directory cargo has filled. Both are
packed as actions/cache does, and the repository is this one. --connection-mb caps every connection,
in megabytes a second, and --delay-ms waits before each answer: a stand-in for a network, not a
measurement of one. Needs git, curl, zstd and a release build. Writes only under target/bench-PID, and removes it.
"""
import argparse
import hashlib
import http.server
import json
import os
import shutil
import statistics
import subprocess
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BENCH = ROOT / f"target/bench-{os.getpid()}"
HOME = BENCH / "home"
WORKSPACE = HOME / "work/app/app"
TOOLCHAINS = HOME / ".rustup/toolchains"


def run(*cmd, **kw):
    return subprocess.run(cmd, check=True, text=True, stdout=subprocess.PIPE, **kw).stdout.strip()


def empty(path):
    shutil.rmtree(path, ignore_errors=True)
    path.mkdir(parents=True)


def pack(archive, *paths):
    """What actions/cache runs. `--format pax` is what both tars call --posix."""
    tar = subprocess.Popen(["tar", "--format", "pax", "-cf", "-", "-P", "-C", WORKSPACE, *paths], stdout=subprocess.PIPE)
    run("zstd", "-q", "-f", "-T0", "-o", str(archive), stdin=tar.stdout)
    if tar.wait():
        raise SystemExit("bench: tar failed")


def hash_file(path):
    return hashlib.sha256(hashlib.sha256(path.read_bytes()).digest()).hexdigest()


class Server(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    archives = {}
    connection_bytes = 0
    delay = 0.0

    def log_message(self, *_):
        pass

    def reply(self, status, body, headers=()):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.send(body)

    def send(self, body):
        step = 1 << 17
        begun, sent = time.perf_counter(), 0
        while sent < len(body):
            self.wfile.write(body[sent : sent + step])
            sent += step
            if self.connection_bytes:
                ahead = sent / self.connection_bytes - (time.perf_counter() - begun)
                if ahead > 0:
                    time.sleep(ahead)

    def do_GET(self):
        time.sleep(self.delay)
        if self.path.startswith("/blob/"):
            body = self.archives[self.path.removeprefix("/blob/")]
            wanted = self.headers["Range"]
            if not wanted:
                return self.reply(200, body)
            first, last = (int(n) for n in wanted.removeprefix("bytes=").split("-"))
            last = min(last, len(body) - 1)
            return self.reply(206, body[first : last + 1], [("Content-Range", f"bytes {first}-{last}/{len(body)}")])
        if "/git/trees/" in self.path:
            listed = (line.split(None, 3) for line in run("git", "ls-tree", "-r", "HEAD", cwd=ROOT).splitlines())
            tree = [{"path": path, "mode": mode, "type": kind, "sha": sha} for mode, kind, sha, path in listed]
            return self.reply(200, json.dumps({"tree": tree, "truncated": False}).encode())
        name = self.path.split("/contents/")[1].split("?")[0]
        self.reply(200, (ROOT / name).read_bytes())

    def do_POST(self):
        time.sleep(self.delay)
        ask = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        name = ask["key"].split("-")[0]
        url = f"http://{self.headers['Host']}/blob/{name}"
        self.reply(200, json.dumps({"ok": True, "matched_key": ask["key"], "signed_download_url": url}).encode())


class Listener(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 128


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--deps", type=Path, required=True)
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--connection-mb", type=float, default=0)
    ap.add_argument("--delay-ms", type=float, default=0)
    a = ap.parse_args()

    empty(HOME)
    WORKSPACE.mkdir(parents=True)
    sysroot = Path(run("rustc", "--print", "sysroot", cwd=ROOT))
    packed = TOOLCHAINS / "1.0-bench"
    host = next(line.split()[1] for line in run("rustc", "-vV", cwd=ROOT).splitlines() if line.startswith("host:"))
    others = {d.name for d in (sysroot / "lib/rustlib").iterdir() if d.is_dir()} - {host, "etc"}
    for part in ("bin", "lib"):
        shutil.copytree(sysroot / part, packed / part, symlinks=True, ignore=lambda _, names: others.intersection(names))
    shutil.copytree(a.deps, WORKSPACE / "target", symlinks=True)
    files = sum(len(names) for _, _, names in os.walk(HOME))
    pack(BENCH / "toolchain.tzst", os.path.relpath(packed, WORKSPACE))
    pack(BENCH / "deps.tzst", "target")
    Server.archives = {n: (BENCH / f"{n}.tzst").read_bytes() for n in ("toolchain", "deps")}
    Server.connection_bytes, Server.delay = a.connection_mb * 1e6, a.delay_ms / 1000
    server = Listener(("127.0.0.1", 0), Server)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    sha = run("git", "rev-parse", "HEAD", cwd=ROOT)
    origin = BENCH / "server/owner"
    empty(origin)
    run("git", "clone", "--quiet", "--bare", str(ROOT), str(origin / "app"))
    repo = f"file://{BENCH}/server"

    env = {**os.environ, "HOME": str(HOME), "GITHUB_WORKSPACE": str(WORKSPACE), "GITHUB_SERVER_URL": repo}
    env |= {"GITHUB_API_URL": url, "GITHUB_REPOSITORY": "owner/app", "GITHUB_SHA": sha, "GITHUB_JOB": "bench"}
    env |= {"RUNNER_OS": "Linux", "RUNNER_ARCH": "X64", "ACTIONS_RESULTS_URL": url, "ACTIONS_RUNTIME_TOKEN": "none"}
    env.pop("GITHUB_TOKEN", None)
    binary = str(ROOT / "target/release/ci-setup")

    said = ""

    def setup(*skip):
        nonlocal said
        said = subprocess.run([binary, *skip], env=env, check=True, text=True, stderr=subprocess.PIPE).stderr

    def sequence():
        setup("--skip=toolchain", "--skip=deps")
        setup("--skip=deps")
        setup("--skip=toolchain")

    def plain():
        """One connection, the whole file, then tar: each step waits for the last."""
        WORKSPACE.mkdir(parents=True, exist_ok=True)
        run("git", "-c", "init.defaultBranch=main", "init", "--quiet", cwd=WORKSPACE)
        run("git", "fetch", "--quiet", "--depth=1", f"{repo}/owner/app", sha, cwd=WORKSPACE)
        run("git", "checkout", "--quiet", sha, cwd=WORKSPACE)
        for name in ("toolchain", "deps"):
            file = BENCH / "downloaded.tzst"
            run("curl", "-sSf", "-o", str(file), f"{url}/blob/{name}")
            # tar may stop at its end marker, before zstd has written the padding after it: that is no error.
            zstd = subprocess.Popen(["zstd", "-dcq", str(file)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            run("tar", "-xf", "-", "-P", "-C", str(WORKSPACE), stdin=zstd.stdout)
            zstd.stdout.close()
            zstd.wait()

    ways = {
        "curl, then tar, one after another": plain,
        "ci-setup, one part after another": sequence,
        "ci-setup": setup,
    }
    times = {name: [] for name in ways}
    for _ in range(a.rounds):
        for name, way in ways.items():
            empty(HOME)
            begun = time.perf_counter()
            way()
            times[name].append(time.perf_counter() - begun)
            got = sum(len(names) for d, _, names in os.walk(HOME) if ".git" not in Path(d).parts)
            tracked = len(run("git", "ls-files", cwd=ROOT).splitlines())
            if got != files + tracked:
                raise SystemExit(f"bench: {name} left {got} files, not {files + tracked}")
    sizes = ", ".join(f"{n} {len(b) / 1e6:.0f} MB" for n, b in Server.archives.items())
    print(f"{sizes}, {files} files; load {os.getloadavg()[0]:.0f}")
    for name, took in times.items():
        print(f"{statistics.median(took):6.2f} s  ({min(took):.2f} to {max(took):.2f})  {name}")
    print(f"\nThe last run:\n{said}", end="")


if __name__ == "__main__":
    try:
        main()
    finally:
        shutil.rmtree(BENCH, ignore_errors=True)
