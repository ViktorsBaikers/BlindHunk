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
blindhunk impact [PATH] [--staged] [--base REV] [--head REV] [--merge-base] [--commit REV]
                 [--include-untracked] [--paths P]... [--symbol NAME|ID] [--query KIND]
                 [--depth N] [--limit N] [--cursor TOKEN] [--history N]
                 [--observe] [--compare] [--tier inspect|trusted-local|isolated]
                 [--format text|json | --json] [--no-color]
blindhunk cache stats [--root ID|ALIAS] [--format text|json | --json] [--no-color]
blindhunk cache prune [--root ID|ALIAS] [--retain-days N] [--max-bytes N] [--yes]
                      [--format text|json | --json] [--no-color]
blindhunk cache repair [--root ID|ALIAS] [--format text|json | --json] [--no-color]
blindhunk data export --output PATH [--root ID|ALIAS] [--format text|json | --json] [--no-color]
blindhunk data purge (--root ID|ALIAS | --all) [--yes] [--format text|json | --json] [--no-color]
blindhunk doctor [--fix [ID]] [--yes] [--policy PATH] [--format text|json | --json] [--no-color]
blindhunk init [--dry-run] [--yes] [--policy PATH] [--format text|json | --json] [--no-color]
blindhunk config explain [--policy PATH] [--format text|json | --json] [--no-color]
blindhunk config approve [--format text|json | --json] [--no-color]
blindhunk install [update|rollback|repair|uninstall] [--host LIST] [--scope project|user] [--yes]
                  [--policy PATH] [--format text|json | --json] [--no-color]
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

## Impact

`blindhunk impact` builds a graph of the project at PATH and answers what a change affects: who calls a symbol, what an
edit probably missed, which helpers already exist and which tests to run. Without `--observe` or `--compare` at an
execution tier it runs nothing but git, and it never writes to the repository.

```text
Show what a change affects: callers, context, missed changes, reuse and tests

Usage: blindhunk impact [OPTIONS] [PATH]

Arguments:
  [PATH]  Directory to analyse (default: the current directory)

Options:
      --staged                  Analyse the index against HEAD instead of the worktree
      --base <REV>              Compare against this revision instead of HEAD
      --head <REV>              Compare with this revision instead of the worktree (needs --base)
      --merge-base              Use the merge base of --base and the head (or HEAD) as the base
      --commit <REV>            Compare this commit with its first parent
      --include-untracked       List untracked files that are not ignored as added
      --paths <P>               Ask about the symbols of files at or below P (repeatable); the whole root is analysed
      --symbol <NAME|BH-SYM-…>  Ask about this symbol, by name or ID
      --query <QUERY>           What to ask; without it, the sections of the change [possible values: callers, callees, importers, consumers, context, missed, reuse, tests, graph]
      --depth <N>               Hops to follow, at most 10 [default: 3]
      --limit <N>               Items a page, at most 500 [default: 50]
      --cursor <TOKEN>          The next_cursor of the page before
      --history <N>             Commits of history to read, at most 5000 [default: 200]
      --observe                 Run the selected tests and record the calls they make (needs --tier)
      --compare                 Run reuse candidates against each other (needs --query reuse)
      --tier <TIER>             Execution tier of --observe and --compare [possible values: inspect, trusted-local, isolated]
      --format <FORMAT>         [default: text] [possible values: text, json]
      --json                    Same as `--format json`
      --no-color                Plain text without colour, as with a non-empty NO_COLOR
  -h, --help                    Print help

Exit codes:
  0  record printed, also when it names files it could not analyse
  2  inconclusive: store_busy, the only retryable error
  3  invalid invocation or refusal; stderr carries the error code and its remedy
  130  an --observe or --compare run was cancelled

Error codes:
  invalid_argument (exit 3)
  unknown_argument (exit 3)
  conflicting_arguments (exit 3)
  io_error (exit 3)
  invalid_revision (exit 3)
  missing_merge_base (exit 3)
  shallow_history (exit 3)
  config_invalid (exit 3)
  config_forbidden (exit 3)
  config_relaxation_refused (exit 3)
  store_error (exit 3)
  store_busy (exit 2)
  git_failed (exit 3)
  symbol_not_found (exit 3)
  symbol_ambiguous (exit 3)
  invalid_cursor (exit 3)
  tier_forbids_execution (exit 3)
  embedding_unavailable (exit 3)
```

| `--query` | Answer |
| --- | --- |
| `callers`, `callees` | Who calls the target, and what the target calls |
| `importers`, `consumers` | Who imports the target's files, and the unchanged code that depends on the target |
| `context` | Before an edit: callers, utilities, boundaries, past fixes and a small test plan; needs `--symbol` or `--paths` |
| `missed` | Unchanged code that the change probably missed |
| `reuse` | Existing helpers like the target |
| `tests` | Tests that reach the target |
| `graph` | Every node and edge |

The target is `--symbol`, or every symbol in the files that `--paths` selects. Without either it is the symbols that
the change touches; `context` needs one of the two, `graph` takes every node, and `--observe` then runs every test of
the graph. Without `--query` the output has one
section each for the changed graph, unmodified consumers, reuse candidates, missed changes and tests. Every edge
carries an `origin` (`proven`, `inferred`, `runtime_observed` or `unresolved`) and a `confidence`; JSON follows
`schemas/impact.v1.schema.json`.

```sh
blindhunk impact
blindhunk impact --symbol handle_refund --query callers
blindhunk impact --symbol User --query consumers --depth 2 --json
blindhunk impact --paths models --query importers
blindhunk impact --query graph --limit 1 --json
```

**Paging.** `--limit` applies to each section on its own, and each page has `total` and `next_cursor`. Pass the cursor
to `--cursor` with the same flags; it is valid only while the repository is unchanged. To count a large graph without
paging through it, read `page.total` of `--limit 1`.

**Tiers.** The default, `inspect`, runs no project code. `--observe` runs the selected tests and records the calls
they make; `--compare` runs reuse candidates against each other on the same inputs. Both need `--tier trusted-local`
or `--tier isolated` and the `python3` entry of your `runners.toml`, below.
They differ without a tier: `--observe` exits 3 `tier_forbids_execution`, while `--compare` still prints the reuse
advice, with each comparison `not_run` for the reason `tier_inspect`.

```sh no-run
blindhunk impact --observe --tier trusted-local
blindhunk impact --symbol is_adult --query reuse --compare --tier isolated
```

**Runner.** `runners.toml` lies in the directory of your `config.toml` (see [Setup](#setup)); nothing in a repository
can set it. This entry serves `--compare` at the isolated tier:

```toml
schema_version = 1

[[runner]]
id = "python3"
program = "/usr/local/bin/python3"
image = "docker.io/library/python:3.13-slim@sha256:608ead88b4be5e5f73e861b3fc7cc07076c9565a907051140a252e4d7be36534"
remedy = "docker pull docker.io/library/python:3.13-slim@sha256:608ead88b4be5e5f73e861b3fc7cc07076c9565a907051140a252e4d7be36534"
```

`program` is the absolute path of the interpreter where it runs: in `image` at `isolated`, on your machine at
`trusted-local`, where `image` is not used. `remedy` is the command that a refusal of the isolated tier prints. Without
an entry `python3` the run is refused as `runner_not_approved`.

`--observe` runs pytest, so at both tiers the interpreter must hold pytest and what the tests import. For `isolated`,
use a pinned image of your own that has them, or keep this one with `program = "/deps/venv/bin/python"` and `deps`, a
directory mounted read-only at `/deps` that holds a `venv/` made as `/deps/venv` in this image, readable by every user,
and a file `.blindhunk-prepared`. `demo prepare --runtime python` names such a directory as `target`; `--apply` fills
it with pytest and the demo's packages only.

**Embedding (optional).** A local model adds one more reuse signal. It is configured only in your own
`$XDG_CONFIG_HOME/blindhunk/embedding.toml` (a file of that name in a repository is ignored), and it runs only with
`--tier isolated`:

```toml
schema_version = 1
runner = "python3"
model = "/home/you/models/embed.py"
dimensions = 384
```

**Residual risks.** The confidence table and the thresholds are uncalibrated heuristics (`calibrated: false`): read
`inferred` results and missed changes as hints. At `trusted-local`, `--observe` and `--compare` run project code with
your permissions, so it can reach the network and read any file you can. The embedding container has no network, and
the user it runs as can read the model file you named.

## Setup

These commands check a repository and machine and wire BlindHunk into a coding host. Start in this order:
`doctor` → `init` → `config approve` → `install`.

| Command | What it does |
| --- | --- |
| `doctor` | Reports readiness by domain, each item `available`, `missing`, `untrusted`, `unverified` or `incompatible` with a remedy; writes nothing |
| `doctor --fix` | Previews fixes. With `--yes` it applies only the safe local ones: store directories, store permissions and recovery of a pending install. `--fix prepare-python` or `prepare-typescript` runs `demo prepare`; design fixes are never applied |
| `init` | For a repository without `.blindhunk.toml`: proposes a minimal one; with `--yes` writes it and approves it, never over an existing file |
| `config explain` | Lists every effective setting with its origin, file, digest and the layer that bounded it |
| `config approve` | Approves the bytes that `.blindhunk.toml` holds at that moment; an unapproved or later changed file is not applied. Linked worktrees share one approval |
| `install` | Plans the managed adapter blocks; `update`, `rollback`, `repair` and `uninstall` change what is installed |

`--yes` applies what `doctor --fix`, `init` and `install` print; without it they change nothing. With `--yes --json`
that text is on stderr before the first write, and stdout holds the one JSON document. `--apply` belongs only
to `demo prepare`. `config approve` has no preview: read the file before you run it. The file that `init` proposes holds
`schema_version` and only the keys that differ from the defaults, which in a directory without git is
`core.incremental = false`.

**Team.** Commit `.blindhunk.toml` and `AGENTS.md`. After a clone, a colleague does not run `init`: the file is there.
They read it, run `blindhunk config approve`, and then `blindhunk install`, which reports the committed block as
installed elsewhere and changes nothing. A policy is a file of the same form that you trust and pass with `--policy`;
the repository may only tighten what it sets. A minimal one:

```toml
schema_version = 1

[repair]
max_iterations = 1
```

Your own settings are in `config.toml`, in the same form: `$BLINDHUNK_HOME/config/config.toml`, else
`$XDG_CONFIG_HOME/blindhunk/config.toml` or `~/.config/blindhunk/config.toml`; on macOS
`~/Library/Application Support/blindhunk/config/config.toml`.

**Scope.** `--scope project`, the default, writes only below the repository root; `--scope user` writes only below
`HOME`, and only this flag selects it: nothing in a repository can. The one released adapter is `agents-md`, a managed
block in the project's `AGENTS.md`, and it has the project scope only, so no released adapter installs with
`--scope user`. A host whose capabilities are all switched off in `[integration]` (`skills = false` for `agents-md`)
gets no block: `install` names the key, `doctor` names it when the block is missing, and `install uninstall` removes
what the install journal of this checkout records.
`claude-code`, `codex`, `pi`, `omp` and `opencode` are refused as `adapter_unsupported`. `update`,
`rollback`, `repair` and `uninstall` act on one scope at a time, on the adapters installed there or on those of
`--host`; repeat them with `--scope user` for the user scope.

**Recovery.** While an interrupted install is pending, the other `install` commands exit 3 `recovery_pending` instead of
applying. `blindhunk install repair` previews returning every file to the last committed state and
`blindhunk install repair --yes` applies it (add `--scope user` for the user scope); `blindhunk doctor --fix --yes` does
it too. A pending file that you edited meanwhile is kept and reported as `user_modified`, and the install is then no
longer pending.

A root is known by its path. The approvals and the install journal belong to whatever repository stands at that path,
also to another one: `repair` there creates again the blocks that were recorded at that path, and says so. A repository
that was moved, or a directory where `git init` ran later, has another root ID and another journal.

**`user_modified`.** A managed block edited inside, or one that lost a marker line, is never overwritten or removed:
that file is kept, the others are processed, and the command exits 3 listing the kept files. Restore the block to its
installed text, or delete the whole block with both marker lines, then run the command again. Edits outside a block are
kept and never cause this. A block that you deleted whole is no edit: `update`, `rollback` and `uninstall` skip it and
name `install repair`, which creates it again. A file that BlindHunk created is deleted only when nothing but
BlindHunk's blocks is in it, and a directory that it created goes when it is empty.

**Report.** `blindhunk doctor --json` prints `doctor.v1` (`schemas/doctor.v1.schema.json`), a stable schema. Exit 0
means that a report was printed, not that anything is ready; only `--fix … --yes` reports an outcome: it ends with the
exit code of the first fix that fails or cannot be listed, and `--fix prepare-python|prepare-typescript --yes` with 0, 2
or 130. `doctor` leaves `node_modules` and `.venv` out of packages, manifests and languages, and reads of each database
its header and schema, not every page. To fail unless every item that `doctor` could determine is `available`:

```sh
report=$(blindhunk doctor --json) && printf '%s\n' "$report" | jq -e 'all(.domains[]; .numerator + .unknown == .denominator)'
```

**Residual risks.**

- an edit of yours that lands between the last check of a target and the rename over it, a window of microseconds, is
  replaced;
- the rename drops the extended attributes of an edited file other than an ACL. A symlink, a file with an ACL or more
  than one hard link, and one that another user or a group you are not in owns, are refused before anything is written;
- `data purge` removes approvals and the install journal. `doctor` then reports the blocks that stay as installed
  elsewhere, as it does in a fresh clone, and `install uninstall` cannot remove them. Purge refuses while an install is
  pending.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | The demonstration matched its expectations (per-stage verdicts are data, not the exit code); also every replay, and a successful `snapshot`, `impact`, `cache`, `data` or setup (`doctor`, `init`, `config`, `install`) command, previews included; `doctor` exits 0 whenever it prints its report, except `--fix … --yes`, where a fix that failed gives its own code |
| 1 | The demonstration did not match its expectations |
| 2 | Inconclusive: a required runner (pytest, node or Vitest) was unavailable or a runner failed, a run ended as `budget_exhausted` (for capped runs see [Errors](#errors)), `budget_unobservable`, `malformed_output` or `refused`, `demo prepare --apply` or `doctor --fix prepare-<rt> --yes` failed, `snapshot`, `impact`, `cache`, `data` or a setup command found the store busy (for `install` also: its lock held), or `snapshot` found no git 2.44 or newer and printed a directory snapshot |
| 3 | Invalid invocation or refusal (see Errors) |
| 130 | Cancelled by SIGINT, or for `demo`, `doctor --fix prepare-<rt> --yes` and `impact --observe` or `--compare` also SIGTERM. For the demonstration stdout stays empty, stderr says `cancelled; N cells not run` and no `--output` file is left behind. `demo prepare --apply` and `doctor --fix prepare-<rt> --yes` clean up, say `cancelled; nothing was prepared` on stderr and exit 130; with `--json` `doctor` still prints its report. An `impact --observe` or `--compare` run exits 130. Other commands, and `impact` without those flags, end by the signal, without a message, and an interrupted `data export` can leave `<output>.tmp-<hex>`, which is safe to delete. |

## Errors

There are two error shapes. A refused execution of `--runtime python` or `typescript` exits 2 with a normal report:
its observations are inconclusive, `run.execution.refusals[]` carries each refusal's `code`, `remedy` and
`diagnostics`, and the text format also prints one `refused: <code>: <remedy>` line per distinct refusal on stderr and
lists every unfinished check with its class and remedy (see [docs/execution.md](docs/execution.md)). A capped run also
has a normal report. It exits 1 if another expected result differs, else 2, and 0 only if no expected result needed the
capped call, which `--stage` allows. Everything else below is the `error` object.

Every invalid invocation exits 3, except `store_busy`, which exits 2. With `--format json` or `--json`, the last line of
stderr is one JSON object (`doctor --fix` writes its repair and preparation reports, and the errors of later fixes,
before it); otherwise one plain `error:` line followed by a `remedy:` line. When the remedy names
`details.root_ids`, `details.task_start_ids`, `details.unsupported`, `details.txn_id`, `details.paths`,
`details.files`, `details.matches` or `details.nearest`, the text form lists those values (root IDs with their paths) between the two.

```json
{"error":{"code":"invalid_argument","message":"invalid value 'ruby' for '--runtime <RUNTIME>'; accepted: native, python, typescript","exit_code":3,"remedy":"`blindhunk demo --help` lists the accepted values and flags","retryable":false,"details":{"argument":"--runtime <RUNTIME>","value":"ruby"}}}
```

`remedy` is a string, `details` an object or `null` and `retryable` a boolean that is true only for `store_busy`.
`code` is one of this closed set:

| Code | Exit | When |
| --- | --- | --- |
| `invalid_argument` | 3 | A flag value is not accepted (`--runtime`, `--tier`, `--stage`, `--variant`, `--format`, `--scope`, `--fix`, `--query`, `--depth`, `--limit`, `--history`), `--tier` of `impact` without `--observe` or `--compare`, `--query context` without a target, or `--host` names an unknown adapter or one without that scope |
| `unknown_argument` | 3 | An unknown flag or command |
| `conflicting_arguments` | 3 | Options that exclude each other: `--json` with `--format`, `--replay` with an execution flag, `--fixture-dir` with `python` or `typescript`, a flag given both before and after an `install` or `config` subcommand, `impact --compare` without `--query reuse` |
| `invalid_fixture` | 3 | `--fixture-dir` is missing, unreadable, over a size limit, holds symlinks or special files, or its manifest or TOML is wrong |
| `invalid_replay` | 3 | The `--replay` file is unreadable, over 16 MiB, not JSON, `schema_version` is not 1, or it is not a report v1 |
| `output_exists` | 3 | The `--output` path, or the `.blindhunk.toml` that `init` would write, already exists (even as a dangling symlink); its bytes stay unchanged |
| `io_error` | 3 | Writing the report failed (missing directory, permissions, closed disk), the `snapshot` or `impact` PATH cannot be read, or a setup command cannot read or write a file (a read-only or foreign install target included) |
| `invalid_revision` | 3 | A revision given to `snapshot` or `impact` does not resolve to a commit or git warns about it, or HEAD names no commit although its branch exists (the branch ref or the commit is damaged; the message holds what git said, when it said anything) |
| `missing_merge_base` | 3 | `snapshot` or `impact` with `--merge-base` found no common ancestor of the two revisions |
| `shallow_history` | 3 | The clone is shallow and a revision, parent or merge base is missing or cannot be proven, or a revision searches history |
| `unknown_task_start` | 3 | `snapshot --task-start` names an ID that was never captured for this worktree |
| `ambiguous_root` | 3 | A root alias matches more than one stored root; `details.root_ids` lists them |
| `store_error` | 3 | The user-private store cannot be created, opened or migrated, or `data purge` found a pending install; the message names the value or backup |
| `store_busy` | 2 | Another blindhunk process holds the store past the 5 s wait, or the install lock of the scope, which fails at once without that wait; retryable |
| `git_failed` | 3 | A `git` run of `snapshot`, `impact` or a setup command timed out (120 s), was killed, failed or broke the plumbing output format; git does not accept the `.git` found (a damaged `HEAD` file included), it is unreadable or a link to a `.git` file, or the request is inside it; a commit's first parent is not a commit; a tree or the index holds one path twice; the checkout belongs to another user; the work tree root is not the directory that holds `.git`; or a revision or task start selection found no git 2.44 or newer. Where a `.git` is at or above the directory, `init`, `config approve` and every `install` command, previews included, also refuse without a usable git 2.44 or newer, or when git finds no work tree there. Other `snapshot` selections without git 2.44 or newer (older git would lazily fetch from a partial-clone remote) are not an error: exit 2, `comparison.reason` `git unavailable` |
| `tier_not_applicable` | 3 | `--tier` with the native runtime: ``add `--runtime python` or `--runtime typescript`, or drop `--tier` to run the native demo`` |
| `adapter_unsupported` | 3 | A selected host has no supported adapter; `details.unsupported` names each with the workspace that owns it; nothing is written |
| `config_invalid` | 3 | A `.blindhunk.toml`, `--policy` file, `config.toml`, `runners.toml` or `embedding.toml` holds an unknown key or an unaccepted value, or a file to install would not parse; the message names the key or block |
| `config_forbidden` | 3 | A layer sets a direct or paid AI setting (`ai.*`) or `core.telemetry` |
| `config_relaxation_refused` | 3 | A user setting, or a repository setting beyond the `--policy` bound, loosens what a lower layer set |
| `concurrent_edit` | 3 | A target changed between the plan and its write; the files already replaced are put back |
| `recovery_pending` | 3 | An interrupted install is pending; `details.txn_id` and `details.paths` name it |
| `rollback_unavailable` | 3 | `install rollback` right after a rollback or an uninstall |
| `user_modified` | 3 | A managed block or file no longer matches what BlindHunk wrote; it is kept, the other files are processed and `details.files` lists the kept ones |
| `unsafe_path` | 3 | A target is a symlink, resolves outside the scope root, has more than one hard link or carries an ACL; nothing is written |
| `symbol_not_found` | 3 | `impact --symbol` names no symbol; `details.nearest` lists the closest names |
| `symbol_ambiguous` | 3 | `impact --symbol` names more than one symbol; `details.matches` lists the `id` and `path` of each |
| `invalid_cursor` | 3 | The `impact --cursor` was not written by this query on this snapshot |
| `tier_forbids_execution` | 3 | `impact --observe` without `--tier`, or with `--tier inspect` |
| `embedding_unavailable` | 3 | The `model` file that the user `embedding.toml` names is missing |

## Local store

blindhunk keeps run history, approvals, the install journal and a disposable result cache in a user-private store
outside every repository: `$BLINDHUNK_HOME/data` (history, approvals, journal and the hash key) and
`$BLINDHUNK_HOME/cache`. `BLINDHUNK_HOME` must be an absolute path (a relative value is a `store_error` that quotes it).
Without it the store lives in `${XDG_DATA_HOME:-$HOME/.local/share}/blindhunk` and
`${XDG_CACHE_HOME:-$HOME/.cache}/blindhunk` on Linux (relative XDG values are ignored) and in
`$HOME/Library/Application Support/blindhunk` and `$HOME/Library/Caches/blindhunk` on macOS. Directories are 0700 and
files 0600; each of `data` and `cache` holds a `.blindhunk-store` marker file. Commands keep their state in the store.
A linked `key`, or one of another type, is refused before anything changes; replace a link with the file that it leads
to, since a new key makes the cached results useless.
`init --yes` and `install … --yes` write to the checkout, or below `HOME` with `--scope user`, and `doctor --fix --yes`,
when it recovers an install, writes where that install wrote; apart from a file you name with `--output`, no other
command writes the checkout, and
none writes `.git`.
(With a split index, git itself refreshes the modification time of `.git/sharedindex.*` when it reads the index; the
bytes of that file and `.git/index` stay the same.)

`demo --fixture-dir` stores each executed cell that passed or failed and reuses it while its inputs are unchanged; the
text report says how many cells were reused and executed, and when the cache was unavailable. A cell whose result
holds what the cache check takes for a URL login (`//user@host`, with or without a scheme, also with escaped slashes
`\/`, or a cut mark `...`, `…`, `\u2026` or `[N chars]` in the host part, or before an `@` in the same word) is not
stored: it runs again each time, with reason `url_userinfo`. The check misses, for example, a raw `/` or space before
the `@` and an unmarked cut that took the `@`. It is wider than the
[redaction of URL logins](docs/execution.md#redaction-and-untrusted-data). From the command line only native runs use
the cache. For pytest and Vitest the cache identity lists installed packages by name and version (Vitest: the lock
file), so a package edited without a version change is not noticed.

`blindhunk cache stats` prints the data and cache directories and, for each root with a cache database, its entries,
bytes and oldest and newest use (text times are RFC 3339 UTC). `cache prune` lists the entries unused for more than
`--retain-days` days (default 30) and, with `--max-bytes`, the oldest of the rest until at most N bytes remain; it
deletes only with `--yes`. `cache repair` quarantines corrupt entries and recreates an unreadable cache database. The
`cache` commands never read or change run history.

`blindhunk data export --output PATH` writes a sanitized JSON archive (`schema_version` `export.v1`) of every run and
task start, per root; `--root ID|ALIAS` limits it to one root. The archive holds redacted argv, environment
variable names with keyed hashes of their values, and task-start file digests re-keyed under the store key
(`BLAKE3-keyed(key, "task-start\0" || stored digest)`, so a plain BLAKE3 of a guessable file such as `.env` cannot be
confirmed). Every file digest in a run's component proofs, and the component keys
derived from them, are re-keyed the same way. Each root also has `observations`, the calls that `impact --observe`
recorded; the digests of their two files leave only re-keyed in the same way. It never holds the hash key, cache payloads,
the roots' stored canonical paths, environment values or file contents; recorded argv keeps whatever paths the user
typed. An archive can still hold a URL login: see
[where one is redacted](docs/execution.md#redaction-and-untrusted-data).
The archive is written to a 0600 temporary file and linked to PATH only when complete, so PATH never holds a partial
archive, and the command never overwrites: an existing PATH (a symlink too, dangling or not) exits 3 `output_exists`
and the existing file stays unchanged. Symlinked parent directories of PATH are allowed. On a filesystem without hard
links (FAT/exFAT, CIFS, some FUSE) the archive is created in place with an exclusive create instead, still never
replacing a file. Export reads only the `data` directory: a damaged `cache` directory never blocks it. A `data`
directory that is a symlink or lacks a valid `.blindhunk-store` marker is a `store_error` (exit 3) naming the path
and reason, never an empty archive, and so is a run history that cannot be examined.

A recovery step of `doctor` names a root ID. `blindhunk data purge --all` without `--yes` deletes nothing and lists the
path of each ID whose run history can be read.

`blindhunk data purge (--root ID|ALIAS | --all)` previews by default: it lists each root's ID, alias, canonical path,
run, task-start and cache-entry counts and bytes, prints an export hint and `nothing deleted` (JSON `applied: false`;
`--all` also reports the root count). Nothing is deleted without `--yes`. `--root --yes` removes exactly that root's
history and cache; `--all --yes` removes the history, cache and key of every root and the store itself, except the
prepared dependencies of the isolated tier (`deps` in the cache directory, which keeps its marker) and the crash journal
(`journal` in the data directory), when present; their directories are reported as `kept`. On macOS the user
`config` directory, which lies in the data directory, is kept too. An alias shared by two roots exits 3
`ambiguous_root` and removes nothing, and an alias is also refused while some other stored root has no recorded alias
or its name cannot be read: pass a root ID. `--root` refuses a root whose own directory is a symlink, naming it; `--all`
keeps the link and what it leads to, and reports the `roots` directory as `kept`. Purge deletes only known store files,
and only below a `data` or
`cache` directory that is a real directory carrying the `.blindhunk-store` marker. With `--yes`, a store directory
that is a symlink or lacks the marker is a `store_error` (exit 3) and nothing is deleted; the preview lists it.
Symlinks are never followed and unknown files are kept. Before deleting, purge takes a write lock on each database
(another blindhunk process holding it exits 2 `store_busy`); afterwards it reports `kept` directories it could not
remove (reported, exit 0). A root directory other than such a link, or after `--all --yes` the `user` directory, that is
still present
afterwards (unknown files kept inside it, or a concurrent write) is `store_error`, exit 3, listing what is left and the
kept directories. A database that cannot be locked for a reason other than busy or corruption, and anything purge
cannot examine, is `store_error` too, with nothing deleted. A scope, database or lock file of what is being purged that
appears, or is swapped, while purge takes its locks is `store_busy`, exit 2, with nothing deleted. Finish a purge that
was stopped with the root ID or `--all`, not an alias; one interrupted after its files were deleted leaves only empty
`roots/<id>` directories, which a rerun of `--all --yes` removes.
Purge also drops the approvals and the install journal of what it removes, so run `blindhunk install uninstall --yes`
first (with `--scope user` too before `--all`) to remove installed blocks. While an install is pending in a selected
scope, purge refuses and deletes nothing: run `blindhunk install repair --yes` first. It is irreversible: export first.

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
