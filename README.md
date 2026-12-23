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
blindhunk snapshot [PATH] [--staged] [--base REV] [--head REV] [--merge-base] [--commit REV]
                   [--paths PATH]... [--include-untracked] [--capture-task-start | --task-start ID]
                   [--format text|json | --json] [--no-color]
blindhunk cache stats [--root ID|ALIAS] [--format text|json | --json] [--no-color]
blindhunk cache prune [--root ID|ALIAS] [--retain-days N] [--max-bytes N] [--yes]
                      [--format text|json | --json] [--no-color]
blindhunk cache repair [--root ID|ALIAS] [--format text|json | --json] [--no-color]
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
status, the entries and one identity per path class. In a Git work tree it compares HEAD with the tracked files of the
work tree and lists the changed paths only, not every file. A directory that is not a Git repository lists every file
and has `comparison: unavailable` with reason `not a git repository`. Text output shows each entry's status, mode,
path and `incomplete` reason; its class and BLAKE3 digests are in `--format json`. Symlinks are never followed (their
digest is that of the link text) and special files are never opened; a file over 16 MiB is `incomplete: too_large`.
The JSON record follows `schemas/snapshot.v1.schema.json`; fields are described in
[docs/snapshot-record.md](docs/snapshot-record.md).

| Flag | Meaning |
| --- | --- |
| `--staged` | Compare the index with HEAD (or with `--base`) instead of the work tree |
| `--base REV` | Compare from REV instead of HEAD |
| `--head REV` | Compare with REV instead of the work tree; needs `--base` |
| `--merge-base` | Use the merge base of `--base` and `--head` (or HEAD) as the base; needs `--base` |
| `--commit REV` | Compare REV with its first parent |
| `--paths PATH` | Keep only entries at or below PATH (relative to the repository root, or to the directory outside Git); repeatable. LFS and generated marks stay |
| `--include-untracked` | Also list untracked files that are not ignored, as added |
| `--capture-task-start` | Record the work tree in the local store and print a task start ID |
| `--task-start ID` | Report only changes since that capture, in the same worktree |

Options that exclude each other exit 3 `conflicting_arguments`. Outside a Git work tree, or without a usable git,
`--staged` and `--include-untracked` change nothing: the whole directory is listed with `comparison: unavailable`
(`--paths` still filters). The other selections need Git: outside a work tree they exit 3 `invalid_argument`, and
without git 2.44 or newer they exit 3 `git_failed` with a message that names the selection.

A skip-worktree file that is on disk is read from disk; its index entry counts only when the file is absent. Parents are
as git reads them from the commits themselves: grafts, replace refs and the commit graph are ignored. The first parent
that `--commit` compares with must be a commit (not a tag, a tree or a missing object), else it exits 3 `git_failed`; no
other parent is checked. `core.ignoreCase` has no effect where the file system tells case apart.

A text that starts with `^` or holds a `:` outside the braces of `@{…}` and `^{…}` (`HEAD:dir`, `:path`, `:/text`) is
not a revision: it exits 3 `invalid_revision` in every clone. So does a revision that git answers with a warning, such as
a name that is both a tag and a branch (give the full ref name) or a date before the start of the reflog (give a commit
ID); only a full ID alone is never questioned. A short hex name that is also the start of an object ID, and
`HEAD@{<n>}` after a branch rename, can be refused this way too, and an entry past the reflog with a parent suffix
(`HEAD@{99}^`, `HEAD@{99}~1`) is `git_failed`, in a shallow clone too. Git takes a ref before an abbreviated ID or
`git describe` output and does not always warn: where others can push tags, give a full commit ID. The record's
`selection.base.commit` and `selection.head.commit` show what was compared (with `--merge-base` the base is the merge
base, not the commit named); examples of what git answers without a word are under
[Accepted limits](docs/snapshot-record.md#accepted-limits). To search history, use
`<revision>^{/text}`, with `.` for a `{` or `}` of the text.
`@{push}` and short IDs follow the repository's configuration, with `core.disambiguate=committish`, never the user's
global one. As in the caller's shell, `^{/text}` matches by the character type (`LC_ALL`, `LC_CTYPE`, `LANG`, found
through `LOCPATH` or `LOCALE_ARCHIVE`) and `<ref>@{<date>}` is read in `TZ` (with `TZDIR`). `HOME` is not passed to git,
so a `~/` path that git reads from the repository's configuration makes it fail (in an `includeIf` condition it just
does not match): write the whole path. A `blindhunk` that is killed outright does not end a git it started; that git
ends by itself unless a file of the repository blocks it.

In a shallow clone these exit 3 `shallow_history`: a first parent that does not resolve to a commit, held or not; any
revision that does not resolve (the forms above excepted); a revision that searches history (`^{/text}`); a missing
merge base; and a merge base that is neither of the two compared commits and could have a better one hidden beyond the
cut.

HEAD counts as unborn only when the branch it names does not exist; a branch ref that is damaged, or that names a
missing or unreadable commit, exits 3 `invalid_revision`.

The repository is the one of the `.git` entry found by walking up from PATH, on the same file system (an empty `.git`
directory is skipped, as git skips it). An entry that git does not accept as a work tree (a missing or damaged `HEAD`
file, no `objects` or `refs`, `core.bare`, a `.git` file whose target is gone), one that cannot be read and a symbolic
link to a `.git` file exit 3 `git_failed`; such a directory is never listed as a plain one. A `core.worktree` that
points elsewhere exits 3 `git_failed` too, as does a request inside a `.git` directory (also reached through a link or
a mount; a link that leads out of a `.git` is followed); submodules and linked worktrees work. A `.git`
file or a `commondir` file may name a repository elsewhere, as linked worktrees and separate git directories do: the
base side and the root ID then come from that repository, while the files still come from the requested tree. An
alternates list supplies objects only. The other accepted limits are listed in
[docs/snapshot-record.md](docs/snapshot-record.md#accepted-limits).

blindhunk does not read the user's or the system's git configuration, so a `safe.directory` set there has no effect:
a checkout owned by another user exits 3 `git_failed` with Git's `dubious ownership` message. Run blindhunk as the
owner of the checkout, or give the checkout to the user who runs it.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | The demonstration matched its expectations (per-stage verdicts are data, not the exit code); also every replay, and a successful `snapshot`, `cache` or `data` command, previews included |
| 1 | The demonstration did not match its expectations |
| 2 | Inconclusive: a required runner (pytest, node or Vitest) was unavailable or a runner failed, a run ended as `budget_exhausted` (for capped runs see [Errors](#errors)), `budget_unobservable`, `malformed_output` or `refused`, `demo prepare --apply` failed, `snapshot`, `cache` or `data` found the store busy, or `snapshot` found no git 2.44 or newer and printed a directory snapshot |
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
one JSON object; otherwise one plain `error:` line followed by a `remedy:` line. When the remedy names
`details.root_ids` or `details.task_start_ids`, the text form lists those IDs (root IDs with their paths) between the two.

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
| `invalid_revision` | 3 | A revision given to `snapshot` does not resolve to a commit or git warns about it, or HEAD names no commit although its branch exists (the branch ref or the commit is damaged; the message holds what git said, when it said anything) |
| `missing_merge_base` | 3 | `snapshot --merge-base` found no common ancestor of the two revisions |
| `shallow_history` | 3 | The clone is shallow and a revision, parent or merge base is missing or cannot be proven, or a revision searches history |
| `unknown_task_start` | 3 | `snapshot --task-start` names an ID that was never captured for this worktree |
| `ambiguous_root` | 3 | A root alias matches more than one stored root; `details.root_ids` lists them |
| `store_error` | 3 | The user-private store cannot be created, opened or migrated; the message names the value or backup |
| `store_busy` | 2 | Another blindhunk process holds the store past the 5 s wait; retryable |
| `git_failed` | 3 | A `git` run of `snapshot` timed out (120 s), was killed, failed or broke the plumbing output format; git does not accept the `.git` found (a damaged `HEAD` file included), it is unreadable or a link to a `.git` file, or the request is inside it; a commit's first parent is not a commit; a tree or the index holds one path twice; the checkout belongs to another user; the work tree root is not the directory that holds `.git`; or a revision or task start selection found no git 2.44 or newer. Other selections without it (older git would lazily fetch from a partial-clone remote) are not an error: exit 2, `comparison.reason` `git unavailable` |
| `tier_not_applicable` | 3 | `--tier` with the native runtime: ``add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo`` |

## Local store

blindhunk keeps run history and a disposable result cache in a user-private store outside every repository:
`$BLINDHUNK_HOME/data` (history and the hash key) and `$BLINDHUNK_HOME/cache`. `BLINDHUNK_HOME` must be an
absolute path (a relative value is a `store_error` that quotes it). Without it the store lives in
`${XDG_DATA_HOME:-$HOME/.local/share}/blindhunk` and `${XDG_CACHE_HOME:-$HOME/.cache}/blindhunk` on Linux
(relative XDG values are ignored) and in `$HOME/Library/Application Support/blindhunk` and
`$HOME/Library/Caches/blindhunk` on macOS. Directories are 0700 and files 0600; each of `data` and `cache` holds a
`.blindhunk-store` marker file. Commands keep their state in the store only and never write the checkout or `.git`.
(With a split index, git itself refreshes the modification time of `.git/sharedindex.*` when it reads the index; the
bytes of that file and `.git/index` stay the same.)

`demo --fixture-dir` stores each executed cell that passed or failed and reuses it while its inputs are unchanged; the
text report says how many cells were reused and executed, and when the cache was unavailable. A cell whose result
holds what the cache check takes for a URL login (`//user@host`, with or without a scheme or escaped slashes, or a cut
mark `...`, `…`, `\u2026` or `[N chars]` in the host part, or before an `@` in the same word) is not stored: it runs
again each time, with reason `url_userinfo`. The check still misses a raw `/` or space before the `@` and a cut without
a mark, and it is wider than the [redaction](docs/snapshot-record.md#accepted-limits) of URL logins in argv, messages
and exports. From the command line only native runs use the cache. For pytest and Vitest the cache identity lists
installed packages by name and version (Vitest: the lock file), so a package edited without a version change is not
noticed.

`blindhunk cache stats` prints the data and cache directories and, for each root with a cache database, its entries,
bytes and oldest and newest use (text times are RFC 3339 UTC). `cache prune` lists the entries unused for more than
`--retain-days` days (default 30) and, with `--max-bytes`, the oldest of the rest until at most N bytes remain; it
deletes only with `--yes`. `cache repair` quarantines corrupt entries and recreates an unreadable cache database. The
`cache` commands never read or change run history.

`blindhunk data export --output PATH` writes a sanitized JSON archive (`schema_version` `export.v1`) of every run and
task start, per root; `--root ID|ALIAS` limits it to one root. The archive holds redacted argv, environment
variable names with keyed hashes of their values, and task-start file digests re-keyed under the store key
(`BLAKE3-keyed(key, "task-start\0" || stored digest)`, so a plain BLAKE3 of a guessable file such as `.env` cannot be confirmed). Every file digest in a run's component proofs, and the component keys
derived from them, are re-keyed the same way. It never holds the hash key, cache payloads,
the roots' stored canonical paths, environment values or file contents; recorded argv keeps whatever paths the user
typed. An archive can still hold a URL login: only the form `scheme://user[:password]@`, with no raw `/` or space before
the `@`, is redacted, and any other, for example a cut login, `//user@host` or one with escaped slashes,
[stays as it is](docs/snapshot-record.md#accepted-limits).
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
history and cache; `--all --yes` removes the history, cache and key of every root and the store itself, except the
prepared dependencies of the isolated tier (`deps` in the cache directory, which keeps its marker) and the crash journal
(`journal` in the data directory), when present; their directories are reported as `kept`. An alias shared by two roots exits 3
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
