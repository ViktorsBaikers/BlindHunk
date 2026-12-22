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

## First isolated run

The `python` and `typescript` runners can run the bundled tests in a container without network. This needs Linux,
Docker 29 or newer and cgroup v2. From the repository root:

```sh
cargo build --release --locked
docker version
target/release/blindhunk demo prepare --runtime python --apply
target/release/blindhunk demo --runtime python --tier isolated
```

`prepare` downloads the pinned image and packages; without `--apply` it only prints what it would do. The last command
exits 0. `demo prepare` prints its next commands with the program as you called it. The `refused:` line on stderr also
names the program that way. Other messages say `blindhunk ...`: run `target/release/blindhunk ...` after
`cargo build`, or `blindhunk ...` after `cargo install --path crates/blindhunk-cli --locked`. See
[docs/execution.md](docs/execution.md#first-isolated-run).

## Usage

```text
blindhunk demo [--runtime native|python|typescript] [--tier trusted-local|isolated]
               [--stage broken|code-only|restored]... [--variant NAME] [--fixture-dir PATH] [--format text|json | --json]
               [--output PATH] [--replay FILE] [--no-color] [--offline] [--no-input]
blindhunk snapshot [PATH] [--format text|json | --json] [--no-color]
blindhunk data export --output PATH [--root ID|ALIAS] [--format text|json | --json] [--no-color]
blindhunk data purge (--root ID|ALIAS | --all) [--yes] [--format text|json | --json] [--no-color]
blindhunk --help | --version
```

| Flag | Meaning |
| --- | --- |
| `--runtime` | `native` (default, built in), `python` (pytest) or `typescript` (Vitest) |
| `--tier` | Execution tier of `python` and `typescript`: `trusted-local` (default) or `isolated` (needs Docker and `demo prepare`; see [docs/execution.md](docs/execution.md)); not for `native` |
| `--stage` | Report only this stage; repeatable. Default: all three |
| `--variant` | Fixture variant; default `standard`. Every bundled fixture (native, python, typescript) also has `mixed-block` and `removed-contract` |
| `--fixture-dir PATH` | Run the native fixture tree at PATH instead of the bundled one (native only; layout in [docs/fixture-format.md](docs/fixture-format.md)) |
| `--format text\|json`, `--json` | Output format; `--json` is `--format json` |
| `--output PATH` | Write the report to a new file instead of stdout. Refuses an existing path and never overwrites |
| `--replay FILE` | Re-render a stored JSON report without running anything; incompatible with `--runtime`, `--tier`, `--stage`, `--variant`, `--fixture-dir` |
| `--no-color` | No colour; also off when stdout is not a terminal or `NO_COLOR` is set and non-empty |
| `--offline`, `--no-input` | Accepted for compatibility. `--offline` does not block the network at `trusted-local`, and `demo prepare --apply` conflicts with it; the demo never prompts |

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
| 2 | Inconclusive: a required runner (pytest, node or Vitest) was unavailable or a runner failed, a run ended as `budget_exhausted` (for capped runs see [Errors](#errors)), `budget_unobservable`, `malformed_output` or `refused`, `demo prepare --apply` failed, or `snapshot`, `cache` or `data` found the store busy |
| 3 | Invalid invocation or refusal (see Errors) |
| 130 | Cancelled by SIGINT, or for `demo` also SIGTERM. For `demo` stdout stays empty, stderr says `cancelled; N cells not run` and no `--output` file is left behind. The other commands end by the signal, without a message, and an interrupted `data export` can leave `<output>.tmp-<hex>`, which is safe to delete. |

## Errors

There are two error shapes. A refused execution of `--runtime python` or `typescript` exits 2 with a normal report:
its observations are inconclusive, `run.execution.refusals[]` carries each refusal's `code`, `remedy` and
`diagnostics`, and the text format also prints one `refused: <code>: <remedy>` line per distinct refusal on stderr and
lists every unfinished check with its class and remedy (see [docs/execution.md](docs/execution.md)). A capped run also
has a normal report. It exits 1 if another expected result differs, else 2, and 0 only if no expected result needed the
capped call, which `--stage` allows. Everything else below is the `error` object.

Every invalid invocation exits 3, except `store_busy`, which exits 2. With `--format json` or `--json`, stderr is
one JSON object; otherwise one plain `error:` line followed by a `remedy:` line.

```json
{"error":{"code":"invalid_argument","details":{"argument":"--runtime <RUNTIME>","value":"ruby"},"exit_code":3,"message":"invalid value 'ruby' for '--runtime <RUNTIME>'; accepted: native, python, typescript","remedy":"`blindhunk demo --help` lists the accepted values and flags","retryable":false}}
```

`remedy` is a string, `details` an object or `null` and `retryable` a boolean that is true only for `store_busy`.
`code` is one of this closed set:

| Code | Exit | When |
| --- | --- | --- |
| `invalid_argument` | 3 | A flag value is not accepted (`--runtime`, `--tier`, `--stage`, `--variant`, `--format`) |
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
| `git_failed` | 3 | `snapshot` found `git` but a run timed out (120 s), failed or broke the plumbing output format; a missing `git`, or one older than 2.44 (which would lazily fetch from a partial-clone remote of the repository), is not an error (exit 2, `comparison.reason` `git unavailable`) |
| `tier_not_applicable` | 3 | `--tier` with the native runtime: ``add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo`` |

## Local store

blindhunk keeps run history and a disposable result cache in a user-private store outside every repository:
`$BLINDHUNK_HOME/data` (history and the hash key) and `$BLINDHUNK_HOME/cache`. `BLINDHUNK_HOME` must be an
absolute path (a relative value is a `store_error` that quotes it). Without it the store lives in
`${XDG_DATA_HOME:-$HOME/.local/share}/blindhunk` and `${XDG_CACHE_HOME:-$HOME/.cache}/blindhunk` on Linux
(relative XDG values are ignored) and in `$HOME/Library/Application Support/blindhunk` and
`$HOME/Library/Caches/blindhunk` on macOS. Directories are 0700 and files 0600; each of `data` and `cache` holds a
`.blindhunk-store` marker file. Commands read and write the store only, never the checkout or `.git`.

`blindhunk data export --output PATH` writes a sanitized JSON archive (`schema_version` `export.v1`) of every run and
task start, per root; `--root ID|ALIAS` limits it to one root. The archive holds redacted argv, environment
variable names with keyed hashes of their values, and task-start file digests re-keyed under the store key
(`BLAKE3-keyed(key, "task-start\0" || stored digest)`, so a plain BLAKE3 of a guessable file such as `.env` cannot be confirmed). It never holds the hash key, cache payloads,
the roots' stored canonical paths, secret values or file contents; recorded argv keeps whatever paths the user typed.
The archive is written to a 0600 temporary file and linked to PATH only when complete, so PATH never holds a partial
archive, and the command never overwrites: an existing PATH (a symlink too, dangling or not) exits 3 `output_exists`
and the existing file stays unchanged. Symlinked parent directories of PATH are allowed. On a filesystem without hard
links (FAT/exFAT, CIFS, some FUSE) the archive is created in place with an exclusive create instead, still never
replacing a file. Export reads only the `data` directory: a damaged `cache` directory never blocks it. A `data` or `cache`
directory that is a symlink or lacks a valid `.blindhunk-store` marker is a `store_error` (exit 3) naming the path
and reason, never an empty archive.

`blindhunk data purge (--root ID|ALIAS | --all)` previews by default: it lists each root's ID, alias, canonical path,
run, task-start and cache-entry counts and bytes, prints an export hint and `nothing deleted` (JSON `applied: false`;
`--all` also reports the root count). Nothing is deleted without `--yes`. `--root --yes` removes exactly that root's
history and cache; `--all --yes` removes the whole store, key included. An alias shared by two roots exits 3
`ambiguous_root` and removes nothing: pass a root ID. Purge deletes only known store files, and only below a `data` or
`cache` directory that is a real directory carrying the `.blindhunk-store` marker. With `--yes`, a store directory
that is a symlink or lacks the marker is a `store_error` (exit 3) and nothing is deleted; the preview lists it.
Symlinks are never followed and unknown files are kept. Before deleting, purge takes a write lock on each database
(another blindhunk process holding it exits 2 `store_busy`); afterwards it reports `kept` directories it could not
remove (reported, exit 0). A root whose directory is still present afterwards (unknown files kept inside it, or a
concurrent write) is `store_error`, exit 3, listing the roots and the kept directories; a database that cannot be
locked for a reason other than busy or corruption is `store_error` too, with nothing deleted. A purge interrupted
after its files were deleted leaves only empty `roots/<id>` directories, which a rerun of `--all --yes` removes. It is
irreversible: export first.

`blindhunk cache stats` and the `cache prune` preview list a `cache` directory that is a symlink or lacks the marker
under `unmarked`; `cache prune --yes` and `cache repair` then exit 3 `store_error` naming it.

## Provisioning the external runners

The native runtime needs nothing. Run these from the repository root once; running the demo never installs anything.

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
node binary or Vitest package.

`--tier isolated` uses neither: it runs in pinned Docker images with its own dependencies, which
`blindhunk demo prepare --runtime python --apply` (and `--runtime typescript`) installs into the user cache.
Without `--apply` the command prints what it would do and changes nothing; see
[docs/execution.md](docs/execution.md#prepare).

External runners only ever see the bundled fixtures and run by default at the `trusted-local`
tier: argv-only approved runner, sanitized environment, private scratch copy, time and output limits; this is not
hostile-code containment: the network stays open, absolute paths outside scratch stay readable and writable, with your
user's rights, a Git worktree alone provides checkout separation only, and polled caps may overshoot by one poll
interval before the kill. At
`isolated` they run in an OCI container from a digest-pinned image with no network, read-only inputs and
dependencies, private tmpfs scratch, all capabilities dropped, no-new-privileges and a non-root user; the host
kernel is shared, so this is not a hostile multi-tenant sandbox. Tiers, caps
and residual risks are in [docs/execution.md](docs/execution.md).

## Development

```sh
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

The fixture files under `fixtures/retry/` are embedded at build time (never `.venv` or `node_modules`).
