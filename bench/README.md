# Benchmarking wt

Run on macOS from a writable directory on the APFS volume you want to measure.
The harness needs Bash, Python 3, and Git, plus Cargo if it builds the binary.
It creates a disposable Git repository, worktrees, and an isolated wt home
under the current directory and removes them on exit.

```sh
bench/run_bench.sh --quick
bench/run_bench.sh
WT_BIN=/absolute/path/to/wt bench/run_bench.sh --quick
BENCH_PACKAGES=64 BENCH_MIB_PER_PACKAGE=4 bench/run_bench.sh
```

By default the harness builds `cargo build --release --locked -p wt-cli`. Quick mode
uses four 1 MiB packages and 30 test lines. The full run uses 192 packages of
8 MiB each (1.5 GiB of payload) and 300 lines. Allow room for multiple copies.
The repository includes an npm lockfile, an ignored synthetic `.env.local`,
and generated package data. Local npm and Node stand-ins supply the package
tree and a fixed runtime ABI without network access. The benchmark requires a
CLI that implements `init`, `trust --exec`, `open --json`, `inspect --json`,
and `run --json -- <command>`.

## Reading the results

- **Cold and warm open.** Wall-clock time includes process launch through
  command completion. Cold open starts with an empty wt dependency cache and
  must report `installed`. Warm open creates a second, ready workspace with
  the same lockfile and must report `cloned`. Fixture generation and CLI
  compilation are outside the measured interval. Cold refers to wt's
  dependency cache. The OS page cache is left in its normal state.
- **Inspect.** The median of five CWD-resolved samples on the warm workspace
  must be strictly below 15 ms. An equal or slower median fails the script.
  Repeat the run to assess variance from process startup and system load.
- **Passing and failing tests.** The same shell script emits ANSI color,
  carriage-return progress, passing lines, and an assertion in failure mode.
  The harness validates the raw exit status and the wt JSON result, then
  reports wall-clock time, estimated tokens, and the percentage reduction
  relative to raw output. Counts include stdout and stderr and use the
  deterministic estimator from wt-core. The tokens-to-first-passing-test
  comparison includes the output of raw `git worktree add`, local `npm ci`,
  and the shell test versus warm `wt open --json` and `wt run --json`.
  This measures command output tokens. Setup output, prompts, model responses,
  and full log files stored by wt are outside the count.
- **Physical disk use.** The change in filesystem used KiB from `df -Pk`
  brackets warm open and includes checkout, metadata, and any concurrent
  writes on the volume. Run on a quiet APFS volume for a cleaner signal.
  `du -sh` can charge shared extents to each clone, so its per-tree total can
  look large even when the volume used few additional physical blocks. The
  cold and warm sample files must have distinct inodes on the same device.
  This rules out a hard link for the sample. The volume delta shows whether
  the new tree also incurred substantial physical allocation. The harness
  labels non-APFS deltas separately.
