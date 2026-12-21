# blindhunk

`blindhunk demo` shows a green pull request that hides a regression: the retry-count fixture passes every
test on the candidate, yet the candidate dropped a requirement the old tests enforced. The demo runs the
fixture's 3x3 suite/production matrix, analyses three stages (`broken`, `code-only`, `restored`) and reports
what each stage can prove. It runs offline and never prompts.

## Quickstart

```quickstart
target/release/blindhunk demo --runtime native # exit 0
```

Build the binary first with `cargo build --release --locked` (or install it with
`cargo install --path crates/blindhunk-cli --locked` and run `blindhunk`). The comment in the block states
the exit code the command returns.

## Usage

```text
blindhunk demo [--runtime native|python|typescript] [--stage broken|code-only|restored]...
               [--variant NAME] [--fixture-dir PATH] [--format text|json | --json]
               [--output PATH] [--replay FILE] [--no-color] [--offline] [--no-input]
blindhunk snapshot [PATH] [--format text|json | --json] [--no-color]
blindhunk --help | --version
```

| Flag | Meaning |
| --- | --- |
| `--runtime` | `native` (default, built in), `python` (pytest) or `typescript` (Vitest) |
| `--stage` | Report only this stage; repeatable. Default: all three |
| `--variant` | Fixture variant; default `standard`. Every bundled fixture (native, python, typescript) also has `mixed-block` and `removed-contract` |
| `--fixture-dir PATH` | Run the native fixture tree at PATH instead of the bundled one (native only; layout in [docs/fixture-format.md](docs/fixture-format.md)) |
| `--format text\|json`, `--json` | Output format; `--json` is `--format json` |
| `--output PATH` | Write the report to a new file instead of stdout. Refuses an existing path and never overwrites |
| `--replay FILE` | Re-render a stored JSON report without running anything; incompatible with `--runtime`, `--stage`, `--variant`, `--fixture-dir` |
| `--no-color` | No colour; also off when stdout is not a terminal or `NO_COLOR` is set and non-empty |
| `--offline`, `--no-input` | Accepted no-ops: the demo is always offline and non-interactive |

Reports follow `schemas/report.v1.schema.json`. A replayed text report starts with a `REPLAY` line and a
replayed JSON report carries `replay.source_run_id` (the stored `run.run_id`); both exit 0 whatever the stored
run concluded. Replay reads at most 16 MiB.

`blindhunk snapshot` prints the snapshot record of PATH (default: the current directory): the root, the comparison
status, every file with its class, mode and BLAKE3 digest, and one identity per path class. A directory that is not a
Git repository has `comparison: unavailable` with reason `not a git repository`. Symlinks are never followed (their
digest is that of the link text) and special files are never opened; a file over 16 MiB is `incomplete: too_large`.
The JSON record follows `schemas/snapshot.v1.schema.json`; fields are described in
[docs/snapshot-record.md](docs/snapshot-record.md).

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | The demonstration matched its expectations (per-stage verdicts are data, not the exit code); also every replay |
| 1 | The demonstration did not match its expectations |
| 2 | Inconclusive: a required runner (pytest, node or Vitest) was unavailable or a runner failed, or `snapshot` found the store busy |
| 3 | Invalid invocation or refusal (see Errors) |
| 130 | Cancelled by SIGINT; stdout stays empty, stderr says `cancelled; N cells not run`, and an `--output` file is not left behind |

## Errors

Every invalid invocation exits 3, except `store_busy`, which exits 2. With `--format json` or `--json`, stderr is
one JSON object; otherwise one plain `error:` line followed by a `remedy:` line.

```json
{"error":{"code":"invalid_argument","details":{"argument":"--runtime <RUNTIME>","value":"ruby"},"exit_code":3,"message":"invalid value 'ruby' for '--runtime <RUNTIME>'; accepted: native, python, typescript","remedy":"`blindhunk demo --help` lists the accepted values and flags","retryable":false}}
```

`remedy` is a string, `details` an object or `null` and `retryable` a boolean that is true only for `store_busy`.
`code` is one of this closed set:

| Code | Exit | When |
| --- | --- | --- |
| `invalid_argument` | 3 | A flag value is not accepted (`--runtime`, `--stage`, `--variant`, `--format`) |
| `unknown_argument` | 3 | An unknown flag or command |
| `conflicting_arguments` | 3 | Options that exclude each other: `--json` with `--format`, `--replay` with an execution flag, `--fixture-dir` with `python` or `typescript` |
| `invalid_fixture` | 3 | `--fixture-dir` is missing, unreadable, over a size limit, holds symlinks or special files, or its manifest or TOML is wrong |
| `invalid_replay` | 3 | The `--replay` file is unreadable, over 16 MiB, not JSON, `schema_version` is not 1, or it is not a report v1 |
| `output_exists` | 3 | The `--output` path already exists (even as a dangling symlink); its bytes stay unchanged |
| `io_error` | 3 | Writing the report failed (missing directory, permissions, closed disk), or the `snapshot` PATH cannot be read |
| `invalid_revision` | 3 | A revision given to `snapshot` does not resolve to a commit |
| `missing_merge_base` | 3 | `snapshot --merge-base` found no common ancestor of the two revisions |
| `shallow_history` | 3 | A revision or merge base is missing because the clone is shallow |
| `unknown_task_start` | 3 | `snapshot --task-start` names an ID that was never captured for this worktree |
| `ambiguous_root` | 3 | A root alias matches more than one stored root; `details.root_ids` lists them |
| `store_error` | 3 | The user-private store cannot be created, opened or migrated; the message names the value or backup |
| `store_busy` | 2 | Another blindhunk process holds the store past the 5 s wait; retryable |
| `git_failed` | 3 | `snapshot` found `git` but a run timed out (120 s), failed or broke the plumbing output format; a missing `git` is not an error (exit 2, `comparison.reason` `git unavailable`) |

## Provisioning the external runners

The native runtime needs nothing. Run these from the repository root once; the demo never installs anything.

Python (needs `uv` and Python 3; pytest and its dependencies are pinned with hashes in `requirements-dev.txt`):

```sh
uv venv fixtures/retry/python/.venv && uv pip install --python fixtures/retry/python/.venv --require-hashes -r fixtures/retry/python/requirements-dev.txt
```

Without `uv`, the same environment from plain Python 3 (needs the `venv` module with `ensurepip`; on Debian/Ubuntu install `python3-venv`):

```sh
python3 -m venv fixtures/retry/python/.venv && fixtures/retry/python/.venv/bin/pip install --require-hashes -r fixtures/retry/python/requirements-dev.txt
```

TypeScript (needs `node` and `npm`; Vitest is pinned in `package-lock.json`):

```sh
npm ci --prefix fixtures/retry/typescript --ignore-scripts
```

Without them `--runtime python` or `--runtime typescript` exits 2 with the exact command above in its
`remedy`. `BLINDHUNK_PYTHON`, `BLINDHUNK_NODE` and `BLINDHUNK_VITEST` point the demo at another interpreter,
node binary or Vitest package. External runners only ever see the bundled fixtures, copied into private
temporary directories; this is not hostile-code containment.

## Development

```sh
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

The fixture files under `fixtures/retry/` are embedded at build time (never `.venv` or `node_modules`).
