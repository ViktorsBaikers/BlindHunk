# Execution

The demo's `python` and `typescript` runtimes run the bundled tests as external programs, at the `trusted-local` tier
on this host or at the `isolated` tier in a container. The `native` runtime evaluates in process, starts nothing and
has no tier. `trusted-local` is not containment: the network is open and code has your user's file rights. How the
runner is built and tested is in [contributing-execution.md](contributing-execution.md).

## First isolated run

The `isolated` tier runs only on Linux and needs:

- Docker 29 or newer, with `docker version` succeeding;
- membership of the `docker` group (or another way to reach the daemon), which is equivalent to root on the host;
- cgroup v2 at `/sys/fs/cgroup`: `stat -f -c %T /sys/fs/cgroup` prints `cgroup2fs`;
- prepared dependencies, once per runtime. Preparing downloads the pinned image and packages.

From the repository root:

```sh
cargo build --release --locked
docker version
target/release/blindhunk demo prepare --runtime python --apply
target/release/blindhunk demo --runtime python --tier isolated
```

`--runtime typescript` works the same way. blindhunk's own messages name the commands as `blindhunk ...`: after
`cargo build` that is `target/release/blindhunk`, after `cargo install --path crates/blindhunk-cli --locked` it is
`blindhunk`. `demo prepare` prints its next commands with the program as you called it. The `refused:` line on stderr
also names the program that way.

When the daemon, the pinned image or the dependencies are missing, the run is refused with `isolation_unavailable` and
the command that fixes it. It never runs at another tier, pulls an image or installs anything.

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

A `trusted-local` run works in a new `bh-work-*` directory under `TMPDIR` (0700) holding a copy of the inputs, with
`HOME`, `TMPDIR` and the `XDG_*` directories inside it. Token, secret, password, cloud-credential, SSH-agent and
container-host variables are never passed on, even when a plan lists them. Before the run returns, the directory is
removed and the processes of the run that BlindHunk can find are killed. [Residual risks](#residual-risks) lists what
can stay, and [Recovery](#recovery) says what happens when that fails. SIGINT or SIGTERM cancels the run and exits
130; a second one ends blindhunk at once, without cleanup.

No input is copied through a symlink, in any component of its path below the snapshot root; the run then ends as
`internal`, naming the input.

## Prepare

`blindhunk demo prepare --runtime python|typescript [--apply]` builds the dependencies of the `isolated` tier. It is
unstable and hidden from `demo --help`; `blindhunk demo prepare --help` lists its flags. Its output is text only: it
has no JSON form (invalid invocations still print the `error` object with `--format json` before `prepare`).

Without `--apply` it prints the image, the lockfile and its BLAKE3, the target directory and the install commands,
then `nothing changed` and the `--apply` command. It starts nothing and writes nothing.

With `--apply` it pulls the pinned image if it is not there, then builds in a container that has a network:

- `python`: a venv, then `pip install --require-hashes --only-binary=:all: --no-deps` of
  `fixtures/retry/python/requirements-dev.txt`. That file is printable ASCII with LF line ends and no `coding` comment;
  each entry is `name[extras]==version` or `name @ http(s)://…/<file>.whl`, an optional ` ; marker`, then only
  `--hash=sha256:<64 hex>`. The last dotted part of a version starts with a digit or is `dev<n>` or `post<n>`. A marker
  holds only letters, digits, spaces and `_.'"<>=!()`. Comment lines and a ` #` comment after an entry are accepted. A
  `\` at the end of a line joins the next line; such a line must not have a ` #` comment. Anything else, which `pip`
  might build from source despite `--only-binary`, is refused before anything starts;
- `typescript`: `npm ci --ignore-scripts` from `fixtures/retry/typescript/package-lock.json`. A registry entry
  whose `integrity` is not one or more well-formed `sha512` hashes is refused before anything starts.

Success ends with the `demo` command to run.

Containers get empty proxy variables and no log driver; behind a proxy, configure it in the Docker daemon or connect
directly for `demo prepare`. Every proxy variable the Docker client configuration would add is set empty, in runs and
in preparation. `DOCKER_TLS_VERIFY` and `DOCKER_CERT_PATH` reach the Docker client only.

The build has a wall limit of 600 s (pulling the image has its own) and no cap on the disk space `/deps` takes.
Each installation step also has the default [caps](#caps): 2 GiB of memory, 256 processes, 1 MiB each of stdout and
stderr, and 256 MiB and 10000 files in each of `/tmp` and `/dev/shm`.
It reports `prepare: step <n>/<total>: <step>` on stderr. The result is `<cache>/deps/<runtime>/<key>`, mounted
read-only into runs; `<key>` changes with the image or the lockfile. `.blindhunk-prepared` is written last, so a
failed or interrupted preparation is never used. A second preparation of the same runtime waits for the first. A
failure names its step, says what to do, ends with the command to run again and exits 2; SIGINT exits 130. `--offline`
allows the preview only: with `--apply` it exits 3 `conflicting_arguments`.

A prepared directory is trusted by its stamp: its contents are not verified again. To rebuild it, delete
`<cache>/deps/<runtime>/<key>` and run `--apply`.

`<cache>` is `$XDG_CACHE_HOME/blindhunk` (`~/.cache/blindhunk`), or `$BLINDHUNK_HOME/cache`. `<cache>/deps` is
disposable. `blindhunk data purge --all` does not remove it: while `<cache>/deps` is a real directory (not a link),
`<cache>` is listed as kept with its store marker, so `cache` commands and later purges still work.

| `--apply` failed because | What to do, then run the same `--apply` command again |
| --- | --- |
| Docker is not installed or not running | install Docker 29 or newer, or start it, until `docker version` succeeds |
| your user may not use the Docker socket | join the `docker` group (root-equivalent) |
| the image or a package cannot be downloaded, or a step reached 600 s | check the network and the registry; see the proxy note above |
| `pip` or `npm` reported another error | fix what it reported |
| `` `<program>` was stopped at the <name> cap of an installation step `` | restore the reviewed lockfile of the checkout, or report the cap if the lockfile is unchanged (no option raises it) |
| no space is left | free disk space for Docker and for `<cache>` |
| another Docker step failed: `the <step> step failed ("<message>")` | fix what Docker reports |
| the lockfile is refused | restore the reviewed lockfile of the checkout |
| the checkout the binary was built from is gone | rebuild blindhunk from your current checkout |

Rootless Docker is not supported yet.

## Errors and refusals

There are two shapes:

1. An invalid invocation exits 3 and prints the `error` object described in README §Errors, for example
   `tier_not_applicable` for `--tier` with the native runtime.
2. A refused execution exits 2 with a full report: its observations are inconclusive with `error_class` `refused`
   or `unsupported_platform`, and `run.execution.refusals[]` lists `code`, `remedy` and `diagnostics`. The text format
   also prints one `refused: <code>: <remedy>` line per distinct refusal on stderr, and with `--output` writes those
   lines into the file; JSON prints nothing there. The CLI
   can reach `isolation_unavailable` and `unsupported_platform`; the other codes are for library callers. A cap is no
   refusal: the observations it ended carry `cap` and `remedy`. The exit is 1 if another expected result differs, else
   2, and 0 only if no expected result needed the capped call, which `--stage` allows.
   The CLI has no option to raise a cap, so the code under test must use less. The `refused:` line names the program as
   you called it; the report says `blindhunk`.

Text output lists every check that did not finish, and every failed one that no finding explains, once per reason:
`check <id>: <status> <error_class>: <remedy>`, or for several `checks <ids> and <n> more (<total> in all): ...` with
at most five ids. A remedy over 2000 characters is cut in the middle. For a `python` or `typescript` run it also shows
the tier with its note, the recovered runs, the diagnostics of a refusal, what was left behind and each capped
observation that no `check` line covers. `--json --output FILE` prints nothing on the terminal, also for a refusal:
the file has the reason. A finding of an `isolated` run prints a reproduce command with
`--tier isolated`.

| Refusal `code` | Cause | Remedy |
| --- | --- | --- |
| `tier_forbids_execution` | The plan asks the `inspect` tier to execute | library callers only: use an executing tier |
| `runner_not_approved` | The program is not the approved runner, or an argument comes from tool output; for `impact`, `runners.toml` has no `python3` entry | `impact`: add the `[[runner]]` entry `python3` to `runners.toml`; library callers: pass the approved runner and no tool output |
| `isolation_required` | An untrusted candidate or a preparation plan targets a tier other than `isolated` | library callers only: use the `isolated` tier |
| `isolation_unavailable` | The isolated backend cannot meet its requirements | the report's `remedy`: meet the [prerequisites](#first-isolated-run), run `prepare --apply`, change the named cap, or fix what Docker reports for the failed step |
| `unsupported_platform` | The operating system does not support the tier | run on Linux |

`isolation_required` has no CLI trigger yet: only library callers can build such a plan.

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
  refusal. At `isolated` the first file over a cap ends collection, and the rest are listed as refused too.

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
| the runner could not start, copy an input, write its journal or write a collected result file | `internal` (`runner_unavailable` for the version probe) | `remedy`; for the journal it names the directory and `BLINDHUNK_HOME` |
| the tests or the fixture source could not be loaded: an import or syntax error, a failing setup or teardown, a probe `load_error` | `collection` | `remedy` for a `load_error` |
| the run finished and collected no test | `no_tests` | |
| `isolated` only: tests could not be collected for want of the network or a module, or a test or hook threw a network error | `dependency` | the `prepare` command as `remedy` |
| a result file that cannot be trusted: not well formed, over 16777216 bytes, a DTD, a JUnit tag with over 64 attributes or an `xmlns` name; a repeated JSON key; a wrong probe result count; probe or version probe stdout that is not UTF-8; a probe value nested deeper than 100 levels; a probe report over 4 MiB once indented | `malformed_output` | `remedy` |
| a result file that was not collected (a symlink or another file that is not regular); a missing report, or one that contradicts itself or the exit code; probe stdout that is not JSON; a pytest or Vitest run that stopped before it ran every test | `protocol` | `remedy` |

pytest stopped early when, at exit 0 or 1, a test case has no name, or a line of its output starts with `!`:
`pytest.exit`, `-x`, `--maxfail` and `session.shouldfail` print such a banner. pytest runs with `--no-summary`, so its
output holds no failure message and no captured output. A test can still print past the capture, with
`capsys.disabled()` or `atexit`. A line of its own that starts with `!` makes the run inconclusive, never conclusive.
`session.shouldstop` ends pytest with exit 2, which is `collection`. Vitest stopped early when a test is `pending`, as
after `bail`; a lost test worker is `non_assertion_failure`.

The result file is written by the process under test, so code that forges it consistently can mislead BlindHunk;
checks on the report alone cannot prevent that.

A process record that cannot be read, or output not read to its end, ends a run as `budget_unobservable`.

Cancellation is reported as `cancelled`. Three endings are ambiguous; all of them are inconclusive:

- A run that fails by itself and leaves a file of at least the file-size limit reports `budget_exhausted` with
  `cap: file_size`.
- A SIGKILL or exit 137 from another cause, such as the OOM killer, after a process used at least 80% of the
  applicable CPU second limit reports `budget_exhausted` with `cap: cpu_time`.
- A scratch tree deeper than 128 levels ends the run as `budget_unobservable`.

## Lost tests

A stage lists at most 100 protection findings, fewer when their evidence would pass 16 MiB; its check
`protection:omitted` and the text output give the number left out.

A test that catches the candidate in the old suite, no longer fails in the stage's suite and has no protection finding
gets the stage the required check `protection:unexplained`, so the stage cannot pass. The check names at most 100 such
tests and their total; a renamed or moved test counts as lost. The id of a pytest test is its name for a module-level
test of the suite file, and is qualified by its class, or by its module in another file, otherwise; Vitest uses the
full name. Tests that share an id are counted: the id is lost when fewer of them fail. Each failed pytest or
`unittest` subtest counts as one. The `contains N failed subtests` failure that pytest adds to the test counts only
when the test has no other failure. Lost tests are counted per id. So a failing check that was swapped for another in
the same test is not seen. Neither is one behind an earlier failing assert. A test must pass on the old base to count.
One that also fails on the corrected code
is left out only when a probe input shows an intended change. So with such an input, a removed test that the corrected
code breaks too is not listed: it cannot be told from a test that the change made obsolete.

## Redaction and untrusted data

Redacted: in recorded `argv`, the values of `--password`, `--token`, `--secret`, `--api-key` and `-p`, and
`Authorization:` header values. The attached form `-pSECRET` is not redacted, and flags other than these are not
recognised, nor are other credential headers such as `Proxy-Authorization:`, `Cookie:` and `X-Api-Key:`. A header is
recognised only at the start of an argument or after its first `=`, as typed or once URL logins are redacted:
`-HAuthorization: …` and a header after a later `=` stay as they are. A header name inside the host part of a URL can
hide the whole argument. Environment values are stored only as keyed hashes.

A URL login is redacted, [in one form only](snapshot-record.md#accepted-limits), in the texts of this list and in no
others:

- recorded `argv`: in a report, that of python and typescript runs; in the history database and in a `data export`
  archive, that of every run they hold;
- every string of the run and task-start records in a `data export` archive, and the component records of a run in the
  history database;
- in a report, the refusals (remedy and diagnostics), the capability check details and the residual risks, which
  include the leftover notes;
- a remedy that comes from a python or typescript runner, wherever it is repeated: from the version check, from how a
  run ended, or from a load error that its probe reports;
- what Docker said, where BlindHunk quotes it;
- recovery warnings;
- the error that `demo prepare --apply` ends with when preparing fails.

Every other text shows a login as it is, whatever it quotes. For example: an error message that quotes an argument or
a file, a contract ID in a remedy, a test name, a failure message, a probe value, a revision as typed in a snapshot
record, and the program's own path as it was called, which remedies and suggested commands repeat: the `remedy` of a
`demo prepare` error in both formats, the `refused:` lines and the commands that `demo prepare` prints. `--replay`
prints the file's content as it is, so treat a report as sensitive as the code that produced it.

Text output escapes control and bidi characters, and no replayed or runner text can start a line that looks like a
`reproduce:` line. JSON keeps the data as it is.

`observations[].failures` details at most 100 failures per run; a last entry says how many more were left out.
Counts and `failing_test_ids` cover all of them. `tests_failed` above the number of recorded failures (100) is the
reliable sign of a cut: a test name can imitate the last entry.

`--replay` refuses a report over 16 MiB once indented.

BlindHunk checks that a report agrees with itself and with the exit code, not that the tests ran: a runner that
lies consistently can still pass.

## Recovery

A run that was killed with its BlindHunk process can leave processes, containers and `bh-work-*` directories. The next
`demo --runtime python|typescript`, `demo prepare --apply` or `doctor --fix prepare-python|prepare-typescript --yes`
cleans them up first. By hand stay, as the warnings below say: a journal directory that is not a directory only this
user can write; a journal file that is left alone (of an unknown version, not this user's alone to write, from another or
an unreadable pid namespace or an unknown boot, naming another run, too large or without a readable start record); an
entry of a machine or Docker daemon that you will not get back; a container or directory that cannot be removed until
Docker or the permissions are fixed; and a process that survived.
`snapshot`, native `demo`, `--replay` and the preparation preview never clean up. The number of recovered runs is in
`run.execution.recovered_runs`, or on stderr when the report has no execution record. Each run is journaled in
`<data>/journal` before it can start (`<data>` is `$BLINDHUNK_HOME/data` or the XDG data directory); if the journal
cannot be written, nothing runs, and the remedy names the directory. No argument, environment name or value, or output
is recorded. A cleanup that fails never fails the command.

What a warning on stderr or an entry in `run.execution.residual_risks` asks of you:

- a container or a directory that cannot be removed: start Docker or fix the permissions, then run any of these
  commands again, or remove it yourself. The journal entry stays until then. A timeout, cancel, cap or unmeasured cap
  keeps its cause; a run that would have ended `Exited` or `Signaled` ends in an error instead, and when a container
  cannot be removed, a refused run becomes `internal` too;
- `journal not recovered: …; fix the owner or mode of that directory, or move aside what is not a directory, and never
  delete it`: the journal directory cannot be read, or is not a directory only this user can write. A file or a dangling
  link at its path is not mended by owner or mode: move it aside. Nothing is recovered until it is fixed, and the entries
  of the directory name what earlier runs still hold, so deleting it loses that;
- `cannot open it`, `cannot examine it`, `cannot lock it` or `cannot read it`, for one journal file: the entry stays, and
  it may still hold a container `bh-<id>`, a `bh-work-` scratch directory and processes in another pid namespace. Fix
  what the warning says, or clean those up by hand when no run is using them and delete the file;
- `cannot delete it: …`: the run of the entry is cleaned up, or never started, but the file stays. Fix the permissions
  of the journal directory;
- a journal file of an unknown version, or one that is not this user's alone to write, is left alone: inspect it and
  delete it yourself;
- `written on another machine, which has to recover it; left alone`: run one of these commands on that machine. A
  machine whose `/etc/machine-id` changes at each boot keeps its old entries with this warning. If you will never get
  the machine that wrote an entry back, delete the journal file and the directories that the warning names;
- `its container is on the Docker daemon "…", not on this one ("…"); point DOCKER_HOST or the docker context at it and
  run again`: do that, so that the next start reaches the daemon that has the container. If you will never get that
  daemon back, delete the journal file and the directories that the warning names;
- `cannot tell which Docker daemon this is (…); start Docker daemon "…" or point DOCKER_HOST at it and run again`:
  start that daemon, or point `DOCKER_HOST` at it, and run again. If you will never get it back, delete the journal
  file and the directories that the warning names;
- `written in another or an unreadable pid namespace`, `cannot tell which boot wrote it`, `names another run`,
  `too large` or `its start record cannot be read`, each `left alone`: clean up what the warning names only when no run
  is using it, and delete the journal file.

Limits:

- a run whose owner is alive is skipped, as is one journaled in another or an unreadable pid namespace;
- after a reboot no process is signalled; only containers and directories are removed;
- all Docker work of one start has 15 seconds and ends on Ctrl-C. When Docker is unavailable or does not answer,
  isolated runs keep their containers, directories and entry until a later start; a warning names each. An isolated
  run that never got a container is kept for 10 minutes, because a failed `docker create` can still land;
- a run is counted once; when that cannot be recorded, a later start counts it again;
- after a cancel, a wall-time kill or a cap breach, also one found only after the program ended (memory, processes,
  artifacts), the calls that remove the containers and the reading of their output have 4 seconds together, so the run
  ends within 5 seconds; a process in uninterruptible kernel sleep is the exception, and on a `hidepid` host an
  unreadable process can take up to 5 s more. An artifact cap is found only after up to 5 s of measuring and 30 s of
  collecting, and the 4 seconds start after them.
  Copying the inputs before a container exists and removing the scratch directory are local file work outside those
  4 seconds; they take as long as the files are large.
  After a cap that could not be measured (`budget_unobservable`), or a scratch cap found after the program ended, the
  4 seconds start when the measurement ends, which itself has up to 5 seconds.
  When `docker create` was started, gave no container id and no container was seen, the run says that one may still land
  and keeps its entry if its client was killed (a cancel, the 30 s limit of a call) or ended with a status above 128,
  or if the run is cancelled by the time the watch for a late container ends. A client
  that loses its connection and exits by itself in a run that is not cancelled is not told of when Docker answers the
  cleanup; the entry is kept and a later start removes the container. While Docker is still down, the run says that it
  cannot remove the container, and keeps the entry;
- a second SIGINT or SIGTERM ends BlindHunk during cleanup, and recovery at a later start does the rest;
- the mount guard and recovery are Linux only. On macOS the entries of crashed runs stay in the journal, with their
  processes, containers, scratch and staging directories;
- on Linux no removal of a scratch directory, at the end of a run or in recovery, and no removal of a staging
  directory in recovery, crosses a mount point. If `mountinfo` lists a mount at or under it, or cannot be read,
  nothing is removed and the entry stays.

## Residual risks

Recorded in `run.execution.residual_risks` for `trusted-local`:

- the network stays open and absolute paths outside scratch stay readable and writable, with your user's rights;
- a descendant whose parent exited before it was journaled can survive a crash;
- polled caps may overshoot by one poll interval before the kill;
- a scratch tree deeper than 128 levels cannot be measured and ends the run as `budget_unobservable`;
- code that sets out to can leave a process running after the run, for example through systemd, cron or Docker;
- only on a host whose `/proc` is mounted with `hidepid`: "/proc hides processes on this host (hidepid), so a process
  that is or becomes non-dumpable can escape the limits and outlive the run".

A process of a `trusted-local` run that is known to survive is named as `left behind: process <pid> …`. It makes the
run an error only if the run ended by itself; a timeout, a cancel or a cap keeps its own cause beside that note. No
later start ends that process, so end the named pid yourself.

A hard core limit of 0 that you set stays 0 at `trusted-local`. A piped `core_pattern` helper is then started and
decides itself whether it stores the dump.

`isolated` cannot be escaped through `hidepid`, but on such a host with rootful Docker an ordinary user cannot read
the container's cgroup file, so every isolated run ends `budget_unobservable`. To fix that, mount `/proc` with a
`gid=` option for a group that you are in, or without `hidepid`.

Recorded for `isolated`:

- the host kernel is shared, so this is not a hostile multi-tenant sandbox;
- code that lowers its core limit to 0 can start a piped core_pattern helper on the host, which decides itself whether
  it stores the dump.

Both tiers set a core limit of 1 byte, the value at which the kernel does not even start a piped `core_pattern`
helper. Rootless Docker is not supported yet.

At both tiers: the result file is written by the process under test, so code that forges it consistently can mislead
BlindHunk; checks on the report alone cannot prevent that.

Recovery also leaves behind:

- a journaled process that changed its process group, or a descendant whose parent already exited unjournaled;
- the `bh-work-*` staging directory of a process killed while no journal entry named it: before the run started, or
  between the end of the run, which removes the entry, and the CLI's own removal of the directory;
- the scratch directory of a process killed between creating it and writing its journal entry.

Two machines without a machine id, or clones with the same one, that share a home and a Docker daemon are not told
apart.
