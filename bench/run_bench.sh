#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
    "") quick=0 ;;
    --quick) quick=1 ;;
    -h|--help) echo "Usage: bench/run_bench.sh [--quick]"; exit 0 ;;
    *) echo "Usage: bench/run_bench.sh [--quick]" >&2; exit 2 ;;
esac
if (( $# > 1 )); then
    echo "Usage: bench/run_bench.sh [--quick]" >&2
    exit 2
fi

root=$(cd "$(dirname "$0")/.." && pwd -P)
fixture_parent=$(pwd -P)
if [[ -n "${WT_BIN:-}" ]]; then
    wt=$(command -v -- "$WT_BIN")
else
    cd "$root"
    cargo build --release --locked -p wt-engine
    wt=${CARGO_TARGET_DIR:-target}/release/wt
fi
wt=$(cd "$(dirname "$wt")" && pwd -P)/$(basename "$wt")
[[ -x "$wt" ]] || { echo "Cannot execute $wt" >&2; exit 1; }

tmp=$(mktemp -d "$fixture_parent/.wt-bench.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

python3 - "$tmp" "$wt" "$quick" <<'PY'
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import time


def run(label, cwd, *args, allowed=(0,)):
    start = time.perf_counter_ns()
    result = subprocess.run(
        args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True,
        timeout=120,
    )
    ms = (time.perf_counter_ns() - start) / 1_000_000
    if result.returncode not in allowed:
        raise ValueError(
            f"{label} exited {result.returncode}: "
            f"{(result.stdout + result.stderr).decode(errors='replace')[:1000]}"
        )
    return ms, result


def payload(label, result):
    try:
        data = json.loads(result.stdout)
        if isinstance(data, dict):
            return data
    except ValueError:
        pass
    raise ValueError(f"{label} expected a JSON object, got {result.stdout[:200]!r}")


def tokens(raw):
    # Match wt-core's estimate_tokens, including Rust's whitespace set.
    text = raw.decode("utf-8", errors="replace")
    whitespace = "\t\n\v\f\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
    pieces = 0
    in_word = False
    for char in text:
        word = (char.isascii() and char.isalnum()) or char == "_"
        pieces += int((word and not in_word) or (not word and char not in whitespace))
        in_word = word
    return max((len(text) * 10 + 34) // 35, (pieces + 1) // 2)


def compare(label, raw, reduced):
    before, after = tokens(raw), tokens(reduced)
    reduction = f"{100 * (before - after) / before:.1f}%" if before else "n/a"
    print(f"{label}: raw={before}, wt={after}, reduction={reduction}")


def used_kib():
    os.sync()
    _, result = run("df", tmp, "df", "-Pk", str(tmp))
    return int(result.stdout.splitlines()[-1].split()[2])


def open_workspace(label, expected_deps):
    ms, result = run(label, repo, wt, "open", "--json")
    data = payload(label, result)
    if data.get("ready") is not True or data.get("deps") != expected_deps:
        raise ValueError(f"{label} expected ready workspace with deps={expected_deps}: {data}")
    path = Path(data["cwd"]).resolve()
    if tmp not in path.parents:
        raise ValueError(f"{label} workspace escaped fixture directory: {path}")
    if not (path / "node_modules/pkg-0000/payload").is_file():
        raise ValueError(f"{label} missing fixture dependency")
    print(f"{label}: {ms:.2f} ms")
    return path, result


def benchmark():
    repo.mkdir()
    home.mkdir()
    shim.mkdir()
    (repo / "package.json").write_text('{"name":"wt-bench","version":"1.0.0"}\n')
    (repo / "package-lock.json").write_text(
        '{"name":"wt-bench","version":"1.0.0","lockfileVersion":3,"packages":{}}\n'
    )
    (repo / ".gitignore").write_text("node_modules/\n.env.local\n")
    (repo / ".env.local").write_text("BENCH_FIXTURE=synthetic\n")
    (repo / "test.sh").write_text("""#!/bin/sh
set -eu
test -s node_modules/pkg-0000/payload
i=0
while [ "$i" -lt "${WT_BENCH_TEST_LINES}" ]; do
    printf '\\033[36m RUN  fixture suite %04d\\033[0m\\r' "$i"
    printf '\\033[32m PASS\\033[0m  fixture test %04d (2 ms)\\n' "$i"
    i=$((i + 1))
done
if [ "$1" = fail ]; then
    printf 'FAIL  fixture.test.js > synthetic assertion\\nAssertionError: expected 1 to equal 2\\n' >&2
    exit 1
fi
printf 'Test Files  1 passed\\nTests       %d passed\\n' "$i"
""")
    npm = shim / "npm"
    npm.write_text("""#!/bin/sh
set -eu
case "$*" in
    --version|-v) echo 10.0.0 ;;
    ci) cp -R "$WT_BENCH_NODE_MODULES" ./node_modules ;;
    *) echo "Unexpected fixture npm invocation: $*" >&2; exit 2 ;;
esac
""")
    npm.chmod(0o755)
    node = shim / "node"
    node.write_text("""#!/bin/sh
set -eu
if [ "$#" -eq 2 ] && [ "$1" = -p ] && [ "$2" = "process.versions.node + ':' + process.versions.modules" ]; then
    echo 20.0.0:115
else
    echo "Unexpected fixture node invocation: $*" >&2
    exit 2
fi
""")
    node.chmod(0o755)
    for index in range(packages):
        package = repo / "node_modules" / f"pkg-{index:04d}"
        package.mkdir(parents=True)
        (package / "package.json").write_text(json.dumps({"name": package.name, "version": "1.0.0"}))
        with (package / "payload").open("wb") as stream:
            for _ in range(mib):
                stream.write(os.urandom(1024 * 1024))

    run("git init", repo, "git", "init", "-q")
    run("git add", repo, "git", "add", ".")
    run("git commit", repo, "git", "-c", "user.name=wt bench",
        "-c", "user.email=bench@example.invalid", "commit", "-qm", "Create benchmark fixture")

    raw = tmp / "raw"
    raw_open_ms, raw_open = run(
        "raw git worktree add", repo, "git", "worktree", "add", "--detach", str(raw), "HEAD",
    )
    raw_install_ms, raw_install = run("raw npm ci", raw, "npm", "ci")
    print(f"raw git worktree add: {raw_open_ms:.2f} ms; raw fixture npm ci: {raw_install_ms:.2f} ms")

    run("wt init", repo, wt, "init")
    (repo / ".worktree.toml").write_text(
        '[files]\nclone = [".env.local"]\n\n[deps.npm]\nstrategy = "auto"\n'
    )
    run("wt trust", repo, wt, "trust", "--all")
    cold, _ = open_workspace("wt open cold", "installed")
    before = used_kib()
    warm, warm_open = open_workspace("wt open warm", "cloned")
    after = used_kib()
    if cold == warm:
        raise ValueError("warm open reused the cold workspace instead of creating a new one")

    _, mounts = run("mount", tmp, "mount")
    device = os.stat(tmp).st_dev
    _, df = run("df", tmp, "df", "-Pk", str(tmp))
    filesystem = df.stdout.splitlines()[-1].split()[0]
    apfs = sys.platform == "darwin" and any(
        line.startswith(filesystem + b" on ") and b"(apfs," in line
        for line in mounts.stdout.splitlines()
    )
    cold_file, warm_file = (
        (workspace / "node_modules/pkg-0000/payload").stat() for workspace in (cold, warm)
    )
    if cold_file.st_dev != device or warm_file.st_dev != device:
        raise ValueError("workspace dependency files are on a different volume")
    if cold_file.st_ino == warm_file.st_ino:
        raise ValueError("cold and warm dependency files unexpectedly share an inode")
    _, du = run("du", tmp, "du", "-sh", str(warm / "node_modules"))
    print(f"{'APFS' if apfs else 'Non-APFS'} volume used delta (warm open): {after - before:+d} KiB")
    print(f"dependency inodes cold/warm: {cold_file.st_ino}/{warm_file.st_ino}; "
          f"warm du -sh: {du.stdout.split()[0].decode()}")

    inspect_samples = []
    for _ in range(5):
        ms, inspection = run("wt inspect", warm, wt, "inspect", "--json")
        inspected = payload("wt inspect", inspection)
        if inspected.get("ready") is not True or Path(inspected["cwd"]).resolve() != warm:
            raise ValueError(f"wt inspect did not resolve the ready warm workspace: {inspected}")
        inspect_samples.append(ms)
    inspect_budget = float(os.environ.get("WT_INSPECT_BUDGET_MS", "15"))
    inspect_ms = median(inspect_samples)
    print(f"wt inspect median (5 runs): {inspect_ms:.2f} ms "
          f"(< {inspect_budget:g} ms: {'PASS' if inspect_ms < inspect_budget else 'FAIL'})")

    for mode, expected in (("pass", 0), ("fail", 1)):
        raw_ms, raw_test = run(f"raw test {mode}", raw, "sh", "./test.sh", mode, allowed=(expected,))
        wt_ms, wt_test = run(f"wt run {mode}", warm, wt, "run", "--json", "--",
                             "sh", "./test.sh", mode, allowed=(0, expected))
        test = payload(f"wt run {mode}", wt_test)
        if test.get("ok") is not (expected == 0) or test.get("exit") != expected:
            raise ValueError(f"wt run {mode} reported unexpected test result: {test}")
        raw_output = raw_test.stdout + raw_test.stderr
        wt_output = wt_test.stdout + wt_test.stderr
        print(f"test {mode}: raw={raw_ms:.2f} ms, wt={wt_ms:.2f} ms")
        compare(f"test {mode} output tokens", raw_output, wt_output)
        if mode == "pass":
            compare("tokens to first passing test (warm)",
                    raw_open.stdout + raw_open.stderr + raw_install.stdout + raw_install.stderr
                    + raw_output,
                    warm_open.stdout + warm_open.stderr + wt_output)
    return 0 if inspect_ms < inspect_budget else 1


tmp, wt = Path(sys.argv[1]), sys.argv[2]
quick = sys.argv[3] == "1"
repo, home, shim = (tmp / name for name in ("repo", "home", "bin"))
env = {
    "PATH": f"{shim}:{os.environ['PATH']}",
    "HOME": str(home),
    "XDG_CACHE_HOME": str(home / ".cache"),
    "XDG_CONFIG_HOME": str(home / ".config"),
    "XDG_DATA_HOME": str(home / ".local/share"),
    "XDG_STATE_HOME": str(home / ".local/state"),
    "TMPDIR": str(tmp),
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_TERMINAL_PROMPT": "0",
    "LC_ALL": "C",
    "WT_BENCH_NODE_MODULES": str(repo / "node_modules"),
    "WT_BENCH_TEST_LINES": "30" if quick else "300",
}
try:
    packages = int(os.environ.get("BENCH_PACKAGES", "4" if quick else "192"))
    mib = int(os.environ.get("BENCH_MIB_PER_PACKAGE", "1" if quick else "8"))
    if packages < 1 or mib < 1:
        raise ValueError("BENCH_PACKAGES and BENCH_MIB_PER_PACKAGE must be positive integers")
    sys.exit(benchmark())
except (ValueError, KeyError, OSError, subprocess.TimeoutExpired) as error:
    sys.exit(f"Benchmark failed: {error}")
PY
