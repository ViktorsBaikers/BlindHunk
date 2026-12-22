# Execution

Project code runs only through `blindhunk-runner`. A run is a typed plan: the tier, one approved runner and its
argv, the input files, an environment allowlist, caps and the result files to collect. The demo's `python` and
`typescript` runtimes build such plans; the `native` runtime evaluates in process, starts nothing and has no tier.

## Tiers

| Tier | What it does | From the CLI |
| --- | --- | --- |
| `inspect` | Runs no project code; a plan at this tier is refused with `tier_forbids_execution` | not selectable (`snapshot` never executes) |
| `trusted-local` | Private scratch copy on the host, sanitized environment, own session, polled caps and rlimits | `demo --runtime python` or `typescript`, the default; `--tier trusted-local` is the same |
| `isolated` | OCI container from a digest-pinned image with prepared dependencies | `demo --runtime python` or `typescript` with `--tier isolated` |

Every report of a `python` or `typescript` run carries the tier's note in `run.containment_note` and, once something
ran or was refused, in `run.execution`:

- `trusted-local`: argv-only approved runner, sanitized environment, private scratch copy, time and output limits;
  this is not hostile-code containment: the network stays open, absolute paths outside scratch stay readable and
  writable, with your user's rights, a Git worktree alone provides checkout separation only, and polled caps may
  overshoot by one poll interval before the kill.
- `isolated`: OCI container from a digest-pinned image with no network, read-only inputs and dependencies, private
  tmpfs scratch, all capabilities dropped, no-new-privileges and a non-root user; the host kernel is shared, so this
  is not a hostile multi-tenant sandbox.
- `inspect`: no project code runs at this tier.

A `trusted-local` run works in a new `bh-work-*` directory under `TMPDIR` (0700) holding a copy of the inputs,
with `HOME`, `TMPDIR` and the `XDG_*` directories inside it. Token, secret, password, cloud-credential, SSH-agent
and container-host variables are never passed on, even when a plan lists them. The directory is removed and every
process of the run is killed before the run returns; [Recovery](#recovery) says what happens when that fails. SIGINT
or SIGTERM cancels the run and exits 130; a second one ends blindhunk at once, without cleanup.

No input is copied through a symlink, in any component of its path below the snapshot root; the run then ends as
`internal`, naming the input.

## Prerequisites

The `isolated` tier runs only on Linux and needs:

- Docker 29 or newer, with `docker version` succeeding;
- membership of the `docker` group (or another way to reach the daemon), which is equivalent to root on the host;
- cgroup v2 at `/sys/fs/cgroup`: `stat -f -c %T /sys/fs/cgroup` prints `cgroup2fs`;
- prepared dependencies, once per runtime: `blindhunk demo prepare --runtime python --apply` and
  `blindhunk demo prepare --runtime typescript --apply`.

Contributors set `BLINDHUNK_REQUIRE_DOCKER=1` for the Docker-backed tests, so a missing daemon fails them instead of
being reported as `NOT-RUN`. `BLINDHUNK_REQUIRE_USERNS=1` likewise makes the mount tests fail instead of skipping. `crates/blindhunk-cli/tests/execution_isolated.rs` also needs both runtimes prepared with
`BLINDHUNK_HOME=$PWD/target/bh-isolated-home` set, from the checkout root.

When the daemon, the pinned image or the dependencies are missing, the run is refused with `isolation_unavailable` and
the command that fixes it. It never runs at another tier, pulls an image or installs anything.

## Prepare

`blindhunk demo prepare --runtime python|typescript [--apply]` builds the dependencies of the `isolated` tier. It is
unstable and hidden from `--help`; a later `doctor --fix` is meant to take it over.

Without `--apply` it prints the image, the lockfile and its BLAKE3, the target directory and the install commands,
then `nothing changed`. It starts nothing and writes nothing.

With `--apply` it pulls the pinned image if it is not there, then builds in a container that has a network:

- `python`: a venv, then `pip install --require-hashes --only-binary=:all: --no-deps` of
  `fixtures/retry/python/requirements-dev.txt`. An entry without `--hash=` is refused before anything starts;
- `typescript`: `npm ci --ignore-scripts` from `fixtures/retry/typescript/package-lock.json`. A registry entry
  whose `integrity` is not one or more well-formed `sha512` hashes is refused before anything starts.

The build has a wall limit of 600 s (pulling the image has its own) and no cap on the disk space `/deps` takes.
It reports `prepare: step <n>/<total>: <step>` on stderr. The result is `<cache>/deps/<runtime>/<key>`, mounted
read-only into runs; `<key>` changes with the image or the lockfile. `.blindhunk-prepared` is written last, so a
failed or interrupted preparation is never used. A second preparation of the same runtime waits for the first. A
failure names its step and exits 2; SIGINT exits 130. `--offline` allows the preview only: with `--apply` it exits 3
`conflicting_arguments`.

A prepared directory is trusted by its stamp: its contents are not verified again. To rebuild it, delete
`<cache>/deps/<runtime>/<key>` and run `--apply`.

`<cache>` is `$XDG_CACHE_HOME/blindhunk` (`~/.cache/blindhunk`), or `$BLINDHUNK_HOME/cache`. `<cache>/deps` is
disposable. `blindhunk data purge --all` does not remove it: while `<cache>/deps` is a real directory (not a link),
`<cache>` is listed as kept with its store marker, so `cache` commands and later purges still work.

## Caps

`run.execution.caps` lists every cap as `{cap, limit, status}`. `status` says how firmly the limit holds:

| Status | Meaning |
| --- | --- |
| `enforced` | The kernel or the runner stops the run at the limit |
| `detected` | Measured by polling every 100 ms; the run can overshoot before it is killed |
| `not_enforced` | Recorded only; nothing holds it |

| `cap` | Unit of `limit` | Default | `trusted-local` status | `isolated` status |
| --- | --- | --- | --- | --- |
| `wall_time` | ms | 60000 | `enforced` | `enforced` |
| `stdout`, `stderr` | bytes | 1048576 each | `enforced` | `enforced` |
| `scratch_bytes` | bytes | 268435456 | `detected` | `enforced` (tmpfs) |
| `scratch_files` | files | 10000 | `detected` | `enforced` (tmpfs) |
| `file_size` | bytes, per file | 268435456 | `enforced` (`RLIMIT_FSIZE`) | not listed: the tmpfs bounds it |
| `memory` | bytes, resident, whole process tree | 2147483648 | `detected` | `enforced` |
| `processes` | live processes (threads count at `isolated`) | 256 | `detected` | `enforced` |
| `cpu_time` | ms, per process, rounded up to whole seconds | 60000 | `enforced` (`RLIMIT_CPU`) | `not_enforced` |
| `cpu_rate` | CPUs | 2; at `isolated` the Docker host's CPU count if that is smaller | `not_enforced` | `enforced` (throttled) |
| `artifact_count` | files | 64 | `enforced` | `enforced` |
| `artifact_bytes` | bytes, all result files together | 268435456 | `enforced` | `enforced` |

At `isolated`, the cgroup event counts and the free space of the tmpfs mounts are read after a run that ended by
itself:

- attribution is inclusive: a tolerated fork failure, a host-wide OOM kill or a nearly full tmpfs can be reported as
  a cap;
- a breach by a background process after the main process has exited may be missed;
- the scratch caps apply to each of the two writable mounts (`/scratch` and `/dev/shm`), not to their sum;
- all result files share a 30 s collection deadline; on a slow host one that is not collected in time is a listed
  refusal.

On macOS `scratch_bytes`, `scratch_files`, `memory` and `processes` are `not_enforced` and a `setsid` child can
escape the kill. A result file (JUnit XML, Vitest JSON) over 16777216 bytes is rejected when it is read.

## Outcomes

A run that does not exit by itself is inconclusive, never a pass or a fail:

| Ending | `error_class` | Also set |
| --- | --- | --- |
| wall time reached | `timeout`, also for the version probe | `cap: wall_time`, `remedy` |
| any other cap | `budget_exhausted` | `cap`, `remedy` |
| a cap could not be measured | `budget_unobservable` | `remedy` |
| refused before anything started | `refused`, or `unsupported_platform` | `remedy`, `run.execution.refusals[]` |
| killed by a signal | `non_assertion_failure` (`runner_unavailable` for the version probe) | |
| the runner could not start, copy an input or write its journal | `internal` (`runner_unavailable` for the version probe) | `remedy`; for the journal it names the directory and `BLINDHUNK_HOME` |
| the tests or the fixture source could not be loaded: an import or syntax error, a failing setup or teardown, a probe `load_error` | `collection` | `remedy` for a `load_error` |
| the run finished and collected no test | `no_tests` | |
| `isolated` only: tests could not be collected for want of the network or a module, or a test or hook threw a network error | `dependency` | the `prepare` command as `remedy` |
| a result file that cannot be trusted: not well formed, over 16777216 bytes, a DTD, a JUnit tag with over 64 attributes or an `xmlns` name; a repeated JSON key; a wrong probe result count; probe stdout that is not UTF-8; a probe value nested deeper than 100 levels; a probe report over 4 MiB once indented | `malformed_output` | `remedy` |
| a missing report, or one that contradicts itself or the exit code; probe stdout that is not JSON; a pytest run that exits 0 after stopping early | `protocol` | `remedy` |

Cancellation is reported as `cancelled`. Three endings are ambiguous; all of them are inconclusive:

- A run that fails by itself and leaves a file of at least the file-size limit reports `budget_exhausted` with
  `cap: file_size`.
- A SIGKILL or exit 137 from another cause, such as the OOM killer, after a process used at least 80% of the
  applicable CPU second limit reports `budget_exhausted` with `cap: cpu_time`.
- A scratch tree deeper than 128 levels ends the run as `budget_unobservable`.

## Errors and refusals

There are two shapes:

1. An invalid invocation exits 3 and prints the `error` object described in README §Errors, for example
   `tier_not_applicable` for `--tier` with the native runtime.
2. A refused execution exits 2 with a full report: its observations are inconclusive with `error_class` `refused`
   or `unsupported_platform`, and `run.execution.refusals[]` lists `code`, `remedy` and `diagnostics`. The text format
   also prints one `refused: <code>: <remedy>` line per distinct refusal on stderr; JSON prints nothing there. The CLI
   can reach `isolation_unavailable` and `unsupported_platform`; the other codes are for library callers. A cap is no
   refusal: the observations it ended carry `cap` and `remedy`, and the exit is 1 or 2 by what could still be compared.

Text output of a `python` or `typescript` run shows the tier with its note, the recovered runs, what was left behind
and each capped observation with its remedy. A finding of an `isolated` run prints a reproduce command with
`--tier isolated`.

| Refusal `code` | Cause |
| --- | --- |
| `tier_forbids_execution` | The plan asks the `inspect` tier to execute |
| `runner_not_approved` | The program is not the approved runner, or an argument comes from tool output |
| `isolation_required` | An untrusted candidate or a preparation plan targets a tier other than `isolated` |
| `isolation_unavailable` | The isolated backend cannot meet its requirements |
| `unsupported_platform` | The operating system does not support the tier |

`isolation_required` has no CLI trigger yet: only library callers can build such a plan.

## Redaction and untrusted data

Redacted: in recorded `argv`, the values of `--password`, `--token`, `--secret`, `--api-key` and `-p`,
`Authorization:` header values and URL logins (`user:password@`); in remedies, URL logins. The attached form
`-pSECRET` is not redacted. Environment values are stored only as keyed hashes.

Not redacted: failure messages, test names, probe values and runner versions are kept verbatim. Flags outside the
list above are not recognised. `--replay` prints the file's content as it is, so treat a report as sensitive as the
code that produced it.

Text output escapes control and bidi characters, and no replayed or runner text can start a line that looks like a
`reproduce:` line. JSON keeps the data as it is.

`observations[].failures` details at most 100 failures per run; a last entry says how many more were left out.
Counts and `failing_test_ids` cover all of them. `tests_failed` above the number of recorded failures (100) is the
reliable sign of a cut: a test name can imitate the last entry.

`--replay` refuses a report over 16 MiB once indented. A stage lists at most 100 protection findings, fewer when their evidence would pass 16 MiB; its check `protection:omitted` and the text output give the number left out.

A test that catches the candidate in the old suite, no longer fails in the stage's suite and has no protection finding
gets the stage the required check `protection:unexplained`, so the stage cannot pass. The check names at most 100 such
tests and their total; a renamed test counts as lost. A test must pass on the old base to count. One that also fails on
the corrected code counts only when no probe input differs. So when a probe input shows an intended change, a removed
test that the corrected code breaks too is not listed: it cannot be told from a test that the change made obsolete.

BlindHunk checks that a report agrees with itself and with the exit code, not that the tests ran: a runner that
lies consistently can still pass, and so can a suite that stops pytest early with its own subclass of `Exit`.

## Recovery

Before anything can run, each run is journaled in `<data>/journal/<run id>.jsonl` (`<data>` is
`$BLINDHUNK_HOME/data` or the XDG data directory; directory 0700, file 0600, every record but a descendant's
fsynced): the owner's pid and start time, the boot id and pid namespace, the scratch path, the `bh-work-*` directory
the CLI staged the runner's files in, the container name and label, then the root process before it is released, each
descendant and the container id. No argument, environment name or value, or output is recorded. A run that cleans up
removes its file. If the journal cannot be written, nothing runs, and the remedy names the journal directory.

`demo --runtime python|typescript` and `demo prepare --apply` first recover the runs whose BlindHunk process is dead.
`snapshot`, native `demo`, `--replay` and the preparation preview never do. Recovery:

- sends SIGKILL only to a journaled pid whose start time and process group still match, and to what descends from
  it at that moment; after a reboot it signals nothing and only removes containers and directories;
- removes only containers labelled `blindhunk.run=<run id>`;
- removes the scratch and the staging directory, each only when it is a real `bh-work-*` directory directly under
  the journaled temporary root, and never any other directory for its name;
- then removes the file. `run.execution.recovered_runs` counts each run once, at the first start that removes
  something of it; a file that must stay is marked, so that later starts do not count the run again. When the mark
  itself cannot be written, a later start counts the run again.

It skips a run whose owner is alive, and one journaled in another or an unreadable pid namespace. It acts only on a
file and directory that this user alone can write. A file of an unknown journal version, or one that fails these
checks, is left alone with a warning on stderr.

A cleanup that fails keeps the entry for the next start and never fails the command. All Docker work of one start has
15 seconds and ends on Ctrl-C. When Docker is unavailable or does not answer, isolated runs keep their containers,
directories and entry until a later start; a warning names each. A container that cannot be removed holds back only its
own run. An isolated run that never got a container is kept for 10 minutes, because a failed
`docker create` can still land.

The mount guard and recovery are Linux only. On macOS the entries of crashed runs stay in the journal, with their
processes, containers, scratch and staging directories.

On Linux no removal of a scratch directory, at the end of a run or in recovery, and no removal of a staging directory
in recovery, crosses a mount point. If
`mountinfo` lists a mount at or under it, or cannot be read, nothing is removed and the entry stays.

A cancel ends every Docker call under way. A container that a cut-short `docker create` still makes is removed by
the sweep that follows or, through the entry, at a later start. When that sweep found none, the run says that a
container may still land and keeps its entry. After a cancel, a wall-time kill or a cap breach, also one found only
after the program ended (memory, processes, scratch, artifacts), the calls that
remove the containers and the reading of their output have 4 seconds together, so the run ends within 5 seconds; a process in uninterruptible kernel sleep is the exception. A listing whose output was not read to its end
counts as a failed one.

Whatever cannot be removed, a container or a scratch directory, is told on stderr and added to
`run.execution.residual_risks`, and its entry stays for recovery. A timeout, cancel or cap keeps its cause; a run
that would have ended `Exited` or `Signaled` ends in an error instead. When a container cannot be removed, a refused run
and one with an unmeasured cap become `internal` too, instead of `refused` or `budget_unobservable`.

## Residual risks

Recorded in `run.execution.residual_risks` for `trusted-local`:

- the network stays open and absolute paths outside scratch stay readable and writable, with your user's rights;
- a descendant whose parent exited before it was journaled can survive a crash;
- polled caps may overshoot by one poll interval before the kill;
- a scratch tree deeper than 128 levels cannot be measured and ends the run as `budget_unobservable`.

For `isolated`: the host kernel is shared, and staged inputs are readable by other local users who know their
random path.

Recovery also leaves behind:

- a journaled process that changed its process group, or a descendant whose parent already exited unjournaled;
- the `bh-work-*` staging directory of a process killed while no journal entry named it: before the run started, or
  between the end of the run, which removes the entry, and the CLI's own removal of the directory.
