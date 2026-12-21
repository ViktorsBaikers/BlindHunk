# Execution

Project code runs only through `blindhunk-runner`. A run is a typed plan: the tier, one approved runner and its
argv, the input files, an environment allowlist, caps and the result files to collect. The demo's `python` and
`typescript` runtimes build such plans; the `native` runtime evaluates in process, starts nothing and has no tier.

## Tiers

| Tier | What it does | From the CLI |
| --- | --- | --- |
| `inspect` | Runs no project code; a plan at this tier is refused with `tier_forbids_execution` | not selectable (`snapshot` never executes) |
| `trusted-local` | Private scratch copy on the host, sanitized environment, own session, polled caps and rlimits | `demo --runtime python` or `typescript`, the default; `--tier trusted-local` is the same |
| `isolated` | OCI container from a digest-pinned image | not yet selectable; `--tier` accepts only `trusted-local` |

Every report of a `python` or `typescript` run carries the tier's note in `run.containment_note` and, once something
ran or was refused, in `run.execution`:

- `trusted-local`: argv-only approved runner, sanitized environment, private scratch copy, time and output limits;
  this is not hostile-code containment: the network stays open, absolute paths outside scratch stay readable, a Git
  worktree alone provides checkout separation only, and polled caps may overshoot by one poll interval before the
  kill.
- `isolated`: OCI container from a digest-pinned image with no network, read-only inputs and dependencies, private
  tmpfs scratch, all capabilities dropped, no-new-privileges and a non-root user; the host kernel is shared, so this
  is not a hostile multi-tenant sandbox.
- `inspect`: no project code runs at this tier.

A `trusted-local` run works in a new `bh-work-*` directory under `TMPDIR` (0700) holding a copy of the inputs,
with `HOME`, `TMPDIR` and the `XDG_*` directories inside it. Token, secret, password, cloud-credential, SSH-agent
and container-host variables are never passed on, even when a plan lists them. The directory is removed and every
process of the run is killed before the run returns. SIGINT or SIGTERM cancels the run and exits 130; a second one
ends blindhunk at once, without cleanup.

## Caps

`run.execution.caps` lists every cap as `{cap, limit, status}`. `status` says how firmly the limit holds:

| Status | Meaning |
| --- | --- |
| `enforced` | The kernel or the runner stops the run at the limit |
| `detected` | Measured by polling every 100 ms; the run can overshoot before it is killed |
| `not_enforced` | Recorded only; nothing holds it |

| `cap` | Unit of `limit` | Default | `trusted-local` status |
| --- | --- | --- | --- |
| `wall_time` | ms | 60000 | `enforced` |
| `stdout`, `stderr` | bytes | 1048576 each | `enforced` |
| `scratch_bytes` | bytes | 268435456 | `detected` |
| `scratch_files` | files | 10000 | `detected` |
| `file_size` | bytes, per file | 268435456 | `enforced` (`RLIMIT_FSIZE`) |
| `memory` | bytes, resident, whole process tree | 2147483648 | `detected` |
| `processes` | live processes | 256 | `detected` |
| `cpu_time` | ms, per process, rounded up to whole seconds | 60000 | `enforced` (`RLIMIT_CPU`) |
| `cpu_rate` | CPUs | 2 | `not_enforced` |
| `artifact_count` | files | 64 | `enforced` |
| `artifact_bytes` | bytes, all result files together | 268435456 | `enforced` |

On macOS `scratch_bytes`, `scratch_files`, `memory` and `processes` are `not_enforced` and a `setsid` child can
escape the kill. A result file (JUnit XML, Vitest JSON) over 16777216 bytes is rejected when it is read.

## Outcomes

A run that does not exit by itself is inconclusive, never a pass or a fail:

| Ending | `error_class` | Also set |
| --- | --- | --- |
| wall time reached | `timeout` (`runner_unavailable` for the version probe) | `cap: wall_time`; the probe sets no `cap` |
| any other cap | `budget_exhausted` | `cap`, `remedy` |
| a cap could not be measured | `budget_unobservable` | `remedy` |
| refused before anything started | `refused`, or `unsupported_platform` | `remedy`, `run.execution.refusals[]` |
| killed by a signal | `non_assertion_failure` (`runner_unavailable` for the version probe) | |
| the runner could not start or copy an input | `internal` (`runner_unavailable` for the version probe) | `remedy` |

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
2. A refused or capped execution exits 2 with a full report. A refusal is listed in `run.execution.refusals[]` with
   `code`, `remedy` and `diagnostics`; the text format also prints one `refused: <code>: <remedy>` line per distinct
   refusal on stderr.

| Refusal `code` | Cause |
| --- | --- |
| `tier_forbids_execution` | The plan asks the `inspect` tier to execute |
| `runner_not_approved` | The program is not the approved runner, or an argument comes from tool output |
| `isolation_required` | An untrusted candidate or a preparation plan targets a tier other than `isolated` |
| `isolation_unavailable` | The isolated backend cannot meet its requirements |
| `unsupported_platform` | The operating system does not support the tier |

`isolation_required` has no CLI trigger yet: only library callers can build such a plan.

## Residual risks

Recorded in `run.execution.residual_risks` for `trusted-local`:

- the network stays open and absolute paths outside scratch stay readable;
- a descendant spawned after the last poll and before a crash can survive;
- polled caps may overshoot by one poll interval before the kill.

For `isolated`: the host kernel is shared, and staged inputs are readable by other local users who know their
random path.
