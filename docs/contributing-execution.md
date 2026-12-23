# Contributing to execution

User behaviour, limits and residual risks are in [execution.md](execution.md). This file holds what only a
contributor needs.

## Plans

Project code runs only through `blindhunk-runner`. A run is a typed plan: the tier, one approved runner and its
argv, the input files, an environment allowlist, caps and the result files to collect. The demo's `python` and
`typescript` runtimes build such plans. In the CLI, `runtime/runner.rs` builds the run plans of both tiers and
`prepare.rs` the preparation plans.

## Tests that need the host

Set `BLINDHUNK_REQUIRE_DOCKER=1` for the Docker-backed tests, so a missing daemon fails them instead of being
reported as `NOT-RUN`. `BLINDHUNK_REQUIRE_USERNS=1` likewise makes the mount tests and the `unshare` no-network test
fail instead of skipping. In a test log `NOT-RUN` and `SKIPPED` mark a check that did not run, and `TOLERATED` a pass
that needed a further attempt or took an accepted second outcome.
`crates/blindhunk-cli/tests/execution_isolated.rs` also needs both runtimes prepared with
`BLINDHUNK_HOME=$PWD/target/bh-isolated-home` set, from the checkout root.

## The journal and recovery

Each run is journaled in `<data>/journal/<run id>.jsonl` (directory 0700, file 0600, every record but a descendant's
fsynced): the owner's pid and start time, the boot id and pid namespace, the scratch path, the `bh-work-*` directory
the CLI staged the runner's files in, the container name and label, then the root process before it is released, each
descendant and the container id. No argument, environment name or value, or output is recorded. A run that cleans up
removes its file.

Recovery handles the runs whose BlindHunk process is dead:

- it sends SIGKILL only to a journaled pid whose start time and process group still match, and to what descends from
  it at that moment;
- it removes only containers labelled `blindhunk.run=<run id>`;
- it removes the scratch and the staging directory, each only when it is a real `bh-work-*` directory directly under
  the journaled temporary root, and never any other directory for its name;
- then it removes the file. `recovered_runs` counts each run once, at the first start that removes something of it; a
  file that must stay is marked, so that later starts do not count the run again.

It acts only on a file and directory that this user alone can write. A cleanup that fails keeps the entry for the next
start and never fails the command. A container that cannot be removed holds back only its own run. A preparation
recovers when it starts and again once it holds its lock.

A cancel ends every Docker call under way. A container that a cut-short `docker create` still makes is removed by the
sweep that follows or, through the entry, at a later start. A listing whose output was not read to its end counts as a
failed one.
