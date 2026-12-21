# BlindHunk — full product requirements and DevRites execution brief

**Target** 1.0, complete open-source distribution · **License** Apache-2.0 · **Primary interface** the developer’s existing coding agent · **Reference date** 2026-12-21

> Build BlindHunk. A developer should be able to ask their usual agent for a change, see exactly which behavior changed and which checks lost their ability to catch a defect, and receive a smaller, verified repair in the same session. A maintainer must be able to reproduce the conclusion offline from the same inputs.

## 0. Start here — instructions to DevRites

Use this entire file as the source PRD for the BlindHunk product. Work in the target product repository. Inspect its actual code, tracked instructions, existing decisions and active DevRites work before creating anything. Preserve unrelated work. If the repository is empty, bootstrap it. If an implementation exists, map it against this contract, retain working behavior and close gaps. Treat every example below as a testable design target, never as proof that a feature exists.

**Host invocation.** Save this file at the project root. With DevRites installed, send exactly one of the following prompts in the indicated host. Enter these prompts in the coding host. Use the installed host syntax if its version differs.

### 0.1 Execution contract

1. Read the full PRD once before scoping. Inventory stable `BH-NN` and `AC-NN` anchors and every applicable matrix row. Record one ownership map in the parent workspace. Use native DevRites requirement and scenario IDs inside each workspace and cross-reference the PRD anchors. Generate atomic acceptance criteria for compound clauses, including negative cases. Preserve the PRD as a source document.
2. Run the installed DevRites lifecycle. Record the ordered sequence in the parent decisions, use bounded continuation workspaces, and finish with an assembled-product release milestone. Follow native size limits. Split large groups as necessary, including individual language and harness adapters. Each atomic criterion has exactly one owner. A workspace exclusion must point to its subsequent owner. Never turn remaining product work into an unowned backlog.
3. Before implementation, pin the execution trust model, comparison semantics, evidence schema and adapter compatibility policy in the relevant owning workspace. Use the first implementation to exercise a real end-to-end case. Keep each subsequent slice independently testable. Prefer a runnable vertical path to empty interfaces.
4. Proceed through the full authorized sequence. When a host, budget or workspace cap intervenes, preserve the native handoff, completed IDs, remaining owners, exact evidence paths and supported resume instruction. Resume from recorded state. A milestone passing Seal only closes its owned scope. Do not silently relax quality gates, alter budgets or mark blocked work complete.
5. For each capability provide implementation, fixtures, counterexamples, automated tests, errors, documentation and reproducible evidence. A mocked adapter, hard-coded report, empty handler, static screenshot, TODO or green command that collected zero tests cannot close a capability. Keep missing external prerequisites visible as `BLOCKED`. Continue unrelated work.
6. Use English for source, identifiers, schemas, docs and default product UI. Let harness feedback follow the user's language where supported. Machine IDs never depend on localization. Ask only for consequential unresolved product decisions. Document reversible implementation choices and their rationale.
7. The final candidate must cover the union of all milestones. Run product-wide acceptance against the assembled artifact. Follow the installed release-manifest and evidence rules. Stop at readiness for human release approval. A prototype, plan, scaffolding or partial feature set is not the requested deliverable.

### 0.2 Product boundaries

BlindHunk supplies checks to existing harnesses and CI. DevRites manages engineering work during implementation. BlindHunk must also work in projects without DevRites. Provide an optional read-only DevRites importer for approved requirements and an evidence export in the product. Never edit workflow decisions, sign off work, approve releases or take over the controller.

Core commitments are local execution, reproducible observations, incremental checks, reversible changes, no BlindHunk account, no mandatory daemon, no required hosted backend, no direct model API or separate provider credentials. Keep a CLI for automation and independent reproduction. A normal interactive user stays in their existing agent.

Exclude an IDE, Git hosting, a new autonomous coding agent, a subscription proxy, a model marketplace, universal correctness claims, automatic source uploads and automatic merges. Support existing workflows including Ponytail, Superpowers and Spec Kit without copying their instructions or requiring their installation.

### 0.3 Working with a large PRD

Use the source PRD as a stable reference. At the first planning boundary record its digest and resolve any overlap with active work. Keep one small sequence index containing PRD anchor, atomic criterion, owner, direct dependencies, evidence location and status. Reopen the relevant sections and shared contracts when a workspace resumes. Avoid copying this entire file into every prompt or managed spec. Detect edits to the source between resumptions and reconcile their acceptance impact.

When the installed DevRites version supports recorded sequence continuation, respect its native sequence budget and the configured continuation preference. Use its deferred-release workflow, one recorded parent sequence, the designated release role for the final workspace and a merged candidate manifest. A budget boundary may require a new invocation. If supported, use `devrites-engine frontier` for read-only inspection. Follow the returned continuation or status guidance. Never fabricate lifecycle state, modify the active selection merely to skip a gate or infer release approval from this document.

## 1. Product outcome and first acceptance case

### 1.1 Who benefits

| User | Job | Observable success |
|---|---|---|
| Developer in a coding agent | Finish a feature without supervising every tool call | One setup, same session, actionable findings, bounded repair, accurate handoff |
| Maintainer | Review an unfamiliar PR quickly | Open the highest-impact finding, see a concrete witness, reproduce it, distinguish intended change from regression |
| Engineer in a legacy monorepo | Improve quality without stopping work on old debt | New and worsened findings gate independently from a navigable baseline |
| Platform team | Apply consistent quality criteria across tools | Versioned policy, trusted runner, reproducible CI verdict and portable reports |
| Developer without AI or network | Check a local change | All deterministic features work with available local toolchains and prepared dependencies |

**Primary outcome.** Increase the fraction of changes that meet the task, preserve required behavior and remain maintainable, under a measured feedback and cost budget. Track independently confirmed regressions found, test protection restored, false blocks, review time, change size, runtime and model use. No global quality number can override broken behavior.

### 1.2 Mandatory runnable case — the green PR that breaks zero

Ship this as `blindhunk demo` using the production comparison engine, a disposable fixture and the real test runner. Include equivalent Python/pytest and TypeScript/Vitest fixtures. The offline binary must also provide a self-contained native demonstration using the same evidence and verdict pipeline. Label its fixture runtime. A replay of stored results must say `REPLAY`.

Cap configured retries at five. An omitted value defaults to three. Explicit zero continues to disable retries. Accepted inputs are nonnegative integers or null. Treat booleans and numeric strings as outside this fixture's domain.

```python
# Base
def retries(value):
    count = 3 if value is None else value
    return count

# Candidate introduced by a coding agent
def retries(value):
    count = value or 3
    return min(count, 5)

# Corrected implementation
def retries(value):
    count = 3 if value is None else value
    return min(count, 5)
```

Old tests check exactly `None → 3`, `0 → 0`, `1 → 1`, `2 → 2`, `4 → 4` and `5 → 5`. Candidate tests replace the zero assertion with `0 <= retries(0) <= 5` and add `9 → 5`. Restored tests retain the cap test and restore zero equality.

| Tests | Base | Candidate | Corrected |
|---|---|---|---|
| Old | 6/6 | 5/6, zero fails | 6/6 |
| Candidate | 6/7, nine fails | 7/7 | 7/7 |
| Restored | 6/7, nine fails | 6/7, zero fails | 7/7 |

The table is the expected result. Generate observed results from real execution. The two executable body lines are reached even when the candidate is wrong. Report line coverage only from measured data, naming the denominator.

The reviewer must see that the new cap is intentional, the zero regression is confirmed by an independent contract, and the changed assertion lost protection. After the code-only fix, reintroducing the fallback defect still passes the candidate tests. After restoring the test, the same defect must be caught. Show the triggering input, both outputs, test diff, relevant source span, isolated rollback, failing assertion and reproduction command.

Repeat with the defect and required change in one contiguous diff block. Reverting that block breaks the required cap. Test sensitivity to a block must never suppress examination of another behavior inside it. Remove the independent contract in a third variant and flag an observed divergence awaiting intent review. Do not invent the correct policy.

## 2. Engineering decisions

### 2.1 Stack and rationale

Use a modular **Rust workspace** with a single main executable, thin host adapters, and opt-in language workers. Optimize cold startup, portability and predictable memory. Use the stable Rust toolchain verified at implementation time, Edition 2024, pin in `rust-toolchain.toml`, document MSRV and commit lockfiles. Verify actual crate names, licenses, compiler support and host APIs before freezing versions. No floating dependencies in release builds. Change a default only with a recorded compatibility, safety, performance or maintenance reason and equivalent acceptance evidence.

| Boundary | Default | Design rule |
|---|---|---|
| CLI, diagnostics, configuration | clap, serde, serde_json, toml, schemars, thiserror, miette, tracing | Versioned data on stdout, progress and diagnostics on stderr. No log text as a machine API |
| Work scheduling | Tokio for I/O and process control, bounded Rayon pool for CPU work | Share one resource budget. Avoid nested unbounded pools and per-file subprocess launches |
| Repository | gix for object reads where supported, system Git for canonical diff, worktrees and merge behavior | Use argv, NUL-safe output, explicit repository roots, no interactive credential requests. Test parity with system Git |
| Syntax and semantics | Oxc for JS/TS, TypeScript compiler API for types, Tree-sitter for cross-language syntax where needed, native resolvers and language workers | One authoritative parser per purpose. Syntax alone cannot establish symbol identity or reachability |
| Graph and search | petgraph or compact indexed adjacency lists, ignore, globset, regex, local SQLite FTS5 when available | Stable symbol and edge IDs, evidence for each edge, no external vector service |
| State | rusqlite with bundled SQLite, transactional migrations, WAL on supported local filesystems, content-addressed blobs, BLAKE3, zstd | Separate disposable cache, private history and versioned team contracts. Rebuild cache without losing approvals |
| Host adapters | Strict TypeScript compiled to minimal host-compatible bundles, Rust CLI bridge, JSON Lines, optional rmcp stdio adapter | No model SDK in the core. No npm runtime for native-only verification |
| Reports | Serverless local HTML with precompiled TypeScript and CSS, semantic DOM and inline SVG, JSON, SARIF 2.1.0, Markdown, JUnit XML | Embed versioned assets. Open via file URL without network, server, fonts or CDN |
| Testing | cargo nextest plus cargo test for doctests, proptest, insta for stable render fixtures, assert_cmd, real language runners, Playwright, host contract fixtures | Snapshots complement semantic assertions. Pin browser and toolchain revisions |
| Release | Cargo build pipeline, platform archives, checksums, signed provenance, SPDX or CycloneDX SBOM, npm platform packages, Homebrew formula and PyPI wrapper | One native binary per supported platform, matching adapter and schema versions |

Prefer reusing project-native lint, type, test, mutation and profiling tools. Keep their configuration intact. Wrap tools out of process through version-checked adapters. Do not embed incompatible licensed code or require every optional tool for startup. Never install dependencies during inspection.

### 2.2 Logical boundaries

Keep these responsibilities separate. Start with the fewest maintainable crates. A module deserves its own crate when it isolates a host ABI, heavyweight dependency, trust boundary or independent test surface.

- `core` defines immutable run plans, identities, findings, requirements, policies, statuses and verdict evaluation. No Git, model, UI or filesystem writes.
- `repo` discovers roots, scopes, snapshots, baselines, owners and isolated copies. `index` handles syntax, symbol resolution, imports, reachability, similarity and test relationships.
- `rules` provides versioned deterministic checks and external diagnostic normalization. `runner` controls execution, quotas, sandboxing, timeouts, cleanup and tool discovery.
- `verify` handles suite transplants, mutations, behavioral comparison, witnesses, minimization, side effects and performance. `history` owns checkpoints, contracts and regression replay.
- `bridge` exposes host events, tools, structured feedback, session budgets and cancellations. `report` projects the same evidence to every output. `cli` wires the pieces.
- Keep host-specific packages under `adapters/`, reusable fixtures under `fixtures/`, schemas under `schemas/`, reference policies under `policies/`, evaluation tools under `bench/` and operator material under `docs/`.
- Stable boundaries are data schemas and versioned commands. No native third-party shared library loading. Accept declarative rules and explicitly trusted external worker processes through a capability protocol.

### 2.3 Hot path and state

On startup identify the worktree and trusted policy, resolve the requested snapshot, reuse eligible artifacts, analyze the changed graph, select checks by risk and intent, then execute a budgeted plan. Persist observations atomically. Before rendering or handing off, verify that the observed tree still matches. Never reuse a previous result to certify newer code.

The default mode is a short-lived process with a persistent local index. An opt-in per-user watcher may keep parsers warm via a private socket or named pipe. It must handle lost file events, reconcile with Git, exit on inactivity and fall back to the CLI. Scope locks and memory to repository, worktree and session. A crash or competing worktree must not corrupt another run.

## 3. Product requirements and acceptance

Every numbered group is mandatory for 1.0. “Opt-in” describes runtime activation, never permission to omit implementation. An unknown result is useful information. Keep observations, interpretations and policy consequences distinct.

### BH-01 · First implementation and reference fixtures

Build a runnable local CLI that reads two real source snapshots and test fixtures, executes the retry case and emits a typed report with the matrix in `1.2. Define tests for the trust and result contracts before implementation. Use only controlled fixtures until the trusted runner is proven. Introduce actual Python and TypeScript runner examples alongside the standalone native fixture. Change a fixture at test time and assert that the resulting evidence changes. No hardcoded verdicts, prerecorded successful checks or network dependencies for the native demo.

**AC-01.** The broken, code-only and fully restored stages are selectable. The first is a confirmed contract violation. In the second the same fault survives the weakened checks and the protection gap remains visible. In the third that fault is caught and all relevant obligations pass. Demonstrate the mixed-block and removed-contract variations. Verify native, Python and TypeScript results and the distinction between the demonstration's success exit and the evaluated candidate's failure.

### BH-02 · Snapshot identity, change selection and reproducibility

- Support worktree against HEAD, staged-only against HEAD, two explicit revisions, merge-base PR comparisons, one commit, untracked source, selected paths and a task-start snapshot including existing edits. Use explicit target selection for CI. Show resolved commits and dirty inputs. A missing merge base or shallow clone requires a precise remedy, never a silently different base.
- Preserve binary, executable-bit, deletion, rename, copy, symlink, Unicode, case-only rename, CRLF, nested workspace, ignored/generated, LFS and submodule semantics. Never follow links outside the root. Keep an incompleteness reason for opaque content. A non-Git directory supports static audit with explicit comparison limitations.
- Compute separate identities for source, test suite, fixtures, CI configuration, policy, environment and task requirements. Include tracked and eligible untracked bytes, workspace-relative paths, relevant modes and generated inputs. Content hashes establish identity only. Preserve staged and unstaged separation.
- Cache keys include comparison pair, applicable transitive inputs, runner and analyzer versions, trusted command template, environment fingerprint, platform, policy, requirements, seed and coverage mapping. Never persist raw secrets. Unknown dependencies widen invalidation. An unrelated change may reuse a component result only through an auditable dependency proof, followed by a fresh run manifest.
- Default to a user-private cache directory with per-root IDs. Provide inspect, export, retention, size limits, deterministic eviction, repair and purge. Migrate transactional state with backups. Preserve reviewed contracts separately from disposable indexes.

**AC-02.** A partially staged file yields different staged and worktree results. Changing only a shared fixture, lockfile, compiler config, policy or test invalidates the appropriate result. A file edit during a run marks affected evidence stale. A dirty checkout including untracked work and index is byte-identical after read-only operations.

### BH-03 · Safe execution and isolation

Treat the checkout, dependencies, commands, test output, generated artifacts and model responses as untrusted input. Distinguish read-only parsing from execution. Parsing a repository must not cause project code, package plugins, compiler extensions, build hooks, Git filters, editors, pagers or dependency installation to run.

| Trust tier | Permitted work | Required boundary |
|---|---|---|
| Inspect | Read selected content, inspect manifests, compute static changes and reports | Internal parsers and restricted read operations. No project execution or outbound network |
| Trusted local | User-approved commands for a trusted checkout | Disposable copy, explicit cwd, sanitized environment, argv allowlist, timeouts, process-tree cleanup. Clearly label that this is not hostile-code containment |
| Isolated | PR code, generated tests, mutations, historical checkouts and untrusted execution | Approved isolated runner with read-only inputs, private scratch, no host sockets, no ambient credentials, no network by default and resource limits. Refuse execution when required isolation is unavailable |

Implement an OCI runner with pinned images and a backend capability check. Use unprivileged ephemeral jobs or a stronger approved sandbox for hostile multi-tenant code. No privileged containers, shared writable dependency caches or access to the user's home, agent sockets, cloud credentials, SSH material or production services. A Git worktree alone provides checkout separation only. Untrusted forks must never receive privileged CI tokens or use a privileged event to run candidate code.

Dependencies are pre-provisioned or prepared in a separate approved phase using reviewed lockfiles. Make offline cache misses actionable. Cap bytes, files, memory, process count, CPU, wall time and log length. Handle cancellation, signals, crashes and concurrent runs. Block path traversal, external symlink writes and artifact injection. Redact secrets before persistence and external handoff. Treat report HTML, log content and repository prompt text as data. Host integrations receive typed findings and bounded excerpts. Never pass issue text, tool output or model-supplied shell strings to an evaluator.

**AC-03.** Use harmless fixtures to verify that install hooks, network requests and reads of synthetic out-of-scope markers are prevented under the proper tier. Test missing isolation, budget exhaustion, a stuck child, cancellation, symlink escape, malformed worker data and injected report markup. Force a crash, recover and verify cleanup, unchanged checkout and zero credential leakage.

### BH-04 · Installation, Doctor and user control

- `blindhunk doctor` is a read-only readiness assessment. Identify VCS, monorepo packages, languages, manifests, runners, reachable baselines, permissions, policy origins, installed adapters and conflicting hooks. Show available, missing, untrusted, unverified and incompatible capabilities with exact remediation. Discover hosts without reading their credentials or unrelated home files.
- `blindhunk init` proposes a minimal repository configuration. `install` shows a plan, selected hosts, scope, modified paths and requested capabilities before any write. Provide per-project and user scopes, selective installation, update, rollback, repair and uninstall. A repository cannot authorize global installation. Respect host trust prompts.
- Preserve comments, custom hooks, precedence, unrelated settings, formatting and file permissions. Use a transaction journal, original file digests and reversible managed blocks. If storage cannot preserve a format, offer a separate file or explicit patch. Abort on concurrent edits. Never overwrite user edits on uninstall. Repeated installation must be idempotent.
- `doctor --fix` previews safe mechanical fixes and requires explicit apply. Route design fixes to the active harness. Provide a readiness breakdown by domain with numerator, denominator and unknown counts. Never estimate test effectiveness from code inspection.

**AC-04.** On clean and customized machines, install twice, upgrade, interrupt an update, recover and uninstall. Outside managed blocks files remain byte-identical. An unsupported adapter is individually identified. Run Doctor on an untrusted fixture without executing its scripts or writing to its tree.

### BH-05 · Project intelligence, impact and reuse

Build a queryable graph of repositories, packages, files, symbols, types, imports, calls, inheritance, routes, jobs, data access, contracts, configuration, tests and docs. Each edge carries origin and confidence. Include aliases, re-exports, public APIs and monorepo boundaries. Distinguish proven, inferred, runtime-observed and unresolved edges. Reflection and dynamic dispatch must be visible and widen analysis.

Before editing, give the agent the current task's relevant callers, existing utilities, boundary constraints, historical regressions and smallest useful test plan. Provide text and JSON queries with paths, source spans, reasons and pagination. Report missing changes by combining dependency evidence, repository conventions, schema links and co-change support with recency and sample size. Discount bulk formatting, vendored code and mass renames. Historical correlation is advisory.

Search for reuse through normalized syntax, semantic symbols, signatures, dependencies and optional local similarity. Compare candidate helpers on valid inputs when safe. Honor business boundaries. Two identical formulas can implement independent policies. Provide a local embedding adapter only if enabled with a user-supplied local model. Never auto-download it or transmit repository content.

**AC-05.** Resolve one aliased helper, one re-export, one cross-package caller and one runtime edge. Locate a missed serializer after a model change. Demonstrate a dynamic caller fallback, false correlation from formatting and identical age checks with different domain owners. No automatic merging of unrelated logic.

### BH-06 · Code quality and architectural drift

Produce an explainable delta against the chosen baseline and a separate whole-repository audit. Each row below requires working detection, source locations, stable rule IDs, explanation, a good and bad fixture, a known legitimate exception, language coverage and a remediation path. Supply at least one real cross-file case per applicable family. Adapt existing analyzers where possible. Deduplicate correlated results while preserving provenance.

| Rule family | Required checks and signals | Guard against bad conclusions |
|---|---|---|
| Integrity | Deleted or weakened assertions, skips, focused tests, fixture/mock changes, snapshot churn, coverage drops, ignored CI failures, type-strictness and quality policy changes | Moving a test or approving a contract migration can be legitimate. Corroborate semantic weakening with execution |
| Masking | Empty catches, swallowed errors, silent fallback, broad suppression, ignored promises/results, unchecked casts and newly disabled rules | Explicitly documented best-effort cleanup has a separate policy |
| Phantom and dependencies | Missing imports, unknown members, wrong signatures, missing exports, incompatible versions, manifest/lock drift, unused and unnecessary dependencies | Offline or dynamic resolution can be unknown. Never fetch or install a suggested package automatically |
| Simplicity | Cognitive and cyclomatic complexity, nesting, argument count, long functions, branching concentration, redundant conversions, wrappers, pass-through layers, speculative configuration and one-use abstractions | File length and abstraction count are prompts for review. Avoid mechanical size limits as a design verdict |
| Reuse and dead code | Exact and normalized clones, repeated business logic, unused files, symbols, exports, dependencies, unreachable paths, obsolete flags | Account for public exports, plugin registration, framework discovery, reflection and generated consumers |
| Architecture | Dependency direction, forbidden imports, cycles, package boundaries, cohesion, excessive coupling, duplicated responsibilities and public interface changes | Enforce only approved boundaries. Treat inferred conventions and SOLID design concerns as proposals |
| Readability and consistency | Naming, idioms, formatting, comments explaining non-obvious intent, stale docs, undocumented exported behavior, inconsistent patterns and code that obscures control flow | Use repository formatters and typed rules. Explanations from a model stay advisory |
| Reliability and resources | Error propagation and typing, null handling, cleanup, unbounded retries, cancellation, timeout use, unawaited work, race indicators, resource lifetime and repeated allocations | Distinguish an observed leak or race from a possible pattern. Use compatible profilers and race detectors in isolated tests |
| Data and APIs | Query count, N+1, transaction boundaries, schema and migration compatibility, pagination, serialization, SDK/OpenAPI drift, background job payloads, cache semantics | Require measured traces or schema evidence for an asserted break |
| Defensive quality | Existing repository security checks, accidental secret exposure with redaction, dependency advisory changes from trusted feeds, permission and input-validation contract regression, sensitive logging | No active probing of live systems. Record advisory freshness. Never include secret bytes in findings |
| Completeness and scope | Placeholders, hard-coded sample answers, unfinished branches, unrelated edits, missed callers, unsupported requirements, test-only success paths | Separate legitimate constants and approved scope expansion from suspected shortcuts |
| Operability and UX | Structured error reporting, documented failure paths, metrics and tracing conventions, accessibility and keyboard checks on affected UI, configuration and rollout notes | Mark runtime and manual requirements explicitly if evidence is missing |

Define metric algorithms and units per language. Compare a symbol with its prior identity across renames. Display absolute measurements and deltas. Keep historic debt visible without creating new failures for unchanged violations. Track complexity distribution, normalized clone ratio, cycle count, dependency growth, public API surface and measured protection over revisions. Mark tool-version discontinuities. Do not compare incompatible denominators. Show architecture drift with the introducing commit and dependency path when known.

Support versioned, reviewable repository rules in TOML and validated AST patterns. Allow importing an existing trusted Semgrep or ast-grep ruleset through a pinned adapter. Suggest candidate rules from guidance such as `AGENTS.md`, existing design decisions and repeated patterns. Preview historical false positives. A maintainer must approve promotion to enforcement.

**AC-06.** Demonstrate all rule families, including a passing implementation that adds a forbidden dependency cycle, an overbuilt wrapper chain, a duplicate of an existing service and a missing export. Gate the explicit new violation, show subjective design concerns separately and leave baseline debt unchanged. A renamed file must not create hundreds of new findings.

### BH-07 · Task intent, requirements and preserved behavior

- Keep a versioned task brief with source spans, objective, acceptance criteria, scope exclusions, invariants, examples, compatibility promises, performance budgets and explicit unknowns. Import plain text, Markdown checklists, structured JSON/TOML, an explicitly selected local issue export and read-only DevRites spec/plan artifacts. Preserve requirement IDs. Optional remote issue and PR import is user-initiated, read-only and provenance tracked.
- The active agent may propose an interpretation. A quoted acceptance criterion, approved contract or trusted reference fixture is independent evidence. A guessed requirement or the candidate implementation cannot serve as its own oracle. Surface contradictions. For contested changes, show the smallest distinguishing input and ask which behavior is intended. Record the decision separately.
- Link every requirement to implementation spans, checks, observed outcomes and remaining gaps. States are `verified`, `violated`, `unverified`, `missing`, `conflicting`, `manual_review` and `not_applicable` with rationale. A selected tool passing does not prove a feature exists. Changing requirements invalidates affected proof. Preserve superseded requirements and human decisions.
- Recognize bug fix, refactor, feature, optimization, migration and intentional breaking change. A refactor preserves its approved surface. A bug fix changes named behavior and preserves the rest in the tested domain. An optimization needs a benchmark. A deliberate break needs a migration decision. Mixed tasks can assign different intent per component.

**AC-07.** Import an eight-requirement CSV workflow with absent cancellation and error export, an implemented but untested duplicate policy and five verified criteria. Show 5 verified, 1 unverified and 2 missing. Reject silent deletion of a requirement, accept an authorized revision and invalidate the affected evidence only.

### BH-08 · Test integrity, effectiveness and lost protection

Identify production changes, test changes, test data, shared mocks, configuration and build changes independently. Discover the actual project command and exact test collection before narrowing. Track test IDs, collection counts, skipped cases, affected branches and reasons for selection. Static selection is a speed optimization. Widen to package or full suite when the mapping is incomplete, tooling changed or a shared dynamic dependency is involved.

For compatible inputs, execute the four combinations below. Overlay only intended subsets in separate roots. Keep named support files and environment revisions explicit. Record incompatible suite transplants as inconclusive, never as semantic failures. Where safe, isolate a single changed assertion, fixture or mock and rerun to locate the cause.

| Production | Tests | Question |
|---|---|---|
| Base | Base | Was the original baseline healthy? |
| Candidate | Candidate | Does the proposed tree pass its own tests? |
| Candidate | Base | Which earlier guarantees could have been lost? |
| Base | Candidate | Does a new regression test actually distinguish the change? |

A regression test requires a specific expected failing assertion or independently confirmed domain failure on the defective revision and a pass on the repair. Compilation, collection, dependency, timeout or unrelated failures do not count. A new endpoint absent on the base may require a compatible fixture, explicit oracle or targeted mutation instead. An intentional API change cannot be classified solely by this matrix.

Run targeted mutations on covered changed branches, changed public boundaries and code reached by modified tests even if production code is unchanged. Include boundary flips, null/default substitutions, removed guards, changed constants, missing calls or writes, swapped arguments and dropped payload fields. Support existing StrykerJS, Python mutation tools, cargo-mutants or equivalent adapters plus narrowly scoped built-in operators. Keep the same fault and compatible production snapshot fixed when comparing old versus new test power.

Record `killed_by_assertion`, `survived`, `uncovered`, `invalid`, `timeout`, `unstable`, `equivalent_confirmed`, `suspected_equivalent` and `not_run`. Record whether the mutant was reached and which test detected it. Report reached mutation score as killed divided by killed plus survived among valid reached classified mutants, with raw counts, excluded statuses and uncovered counts always visible. Empty denominator means unavailable. A survivor indicates a test gap candidate. It cannot alone prove an application bug.

For important findings repeat controls and challenge in fresh processes. Detect order dependence, flaky assertions, tests that only confirm their mocks, vacuous assertions, unobserved exceptions, drift between mock and real local contracts, snapshot overwrites and stale success reports. Confirm loss only if the stable old suite detects an applicable fault that the stable candidate suite misses under comparable conditions. Link restored tests to that fault and replay it.

**AC-08.** Produce all nine `1.2 results, catch an unchanged test weakened through its fixture, distinguish a legitimate renamed test and an unavailable import, classify a timeout and unstable failure correctly and expose an uncovered branch. Refuse a successful run with zero tests when tests are required. Prove a restored assertion catches the same defect.

### BH-09 · Behavioral diff, witnesses and change attribution

- Compare agreed public observations under the same seed and environment. Capture normalized return values, error classes and relevant fields, public serialization, ordered events, writes, transaction outcomes, job enqueues, files and requests to controlled local doubles. Stable capture rules must preserve meaningful order, multiplicity, IDs and error differences. Redact sensitive values. No production traffic replay by default.
- Source inputs from approved examples, existing tests, safe synthetic fixtures, type and schema boundaries, branch constants, historical witnesses and property-based generators. Include empty, zero, null, maximum, Unicode, pagination, invalid domain, duplicate, time-zone and retry cases where applicable. Separate valid-domain failures from invalid-input behavior. Record origin, domain, seeds, trial count and time budget.
- Support preservation, intentional transformation, idempotency, ordering, round-trip, conservation and domain-specific predicates. Serialize approved deterministic predicates with versioned semantics, typed operands and bounded generators. No arbitrary code in shared configuration. Project-defined executable checks require the runner trust policy.
- Compare base, candidate and a candidate with one edit reverted. Use syntax units where possible, then dependency-aware groups. Revert production edits independently of test edits. Try bounded group minimization when edits interact. Reject non-building controls. Distinguish `test_sensitive`, `untested_change`, `observed_divergence`, `redundancy_candidate`, `attributed` and `inconclusive` as separate facets. Absence of a discovered difference never licenses deletion.
- Shrink a witness while preserving the original failure predicate and valid input domain. Retest both controls and the witness at least twice in fresh isolated executions for blocking conclusions. Report instability, smallest observed case, normalization and remaining untested surface. Capture a patch or regression-test proposal and a command referencing only a stored run/case ID.
- Show a requirement-linked regression only when an independent oracle supports that conclusion. Distinguish verified desired behavior change, unclassified divergence and preserved behavior within the sampled cases.

**AC-09.** A combined edit passes its existing tests and changes zero semantics. Find zero and explain the cap. A two-edit interaction requires grouped replay. Reordering an unordered result does not trigger a finding, while dropping a duplicate event does. A wrong old implementation intentionally fixed does not produce a false regression. An unstable clock yields inconclusive evidence.

### BH-10 · Trust Map and reviewer experience

The same immutable run powers the CLI, host response, offline HTML, Markdown PR summary, SARIF and CI. A finding links requirement → symbols and edits → executed checks → observations → decision → repair → retest. One edit may have multiple witnesses. One requirement may span many files. Summaries must reconcile lines, hunks and checks without double counting. Use a single dominant state for a display count and preserve all underlying facets.

The default report answers, in order, what is broken, why it is believed, where to reproduce it, what to do next, what changed intentionally and what remains unknown. Lead with the most actionable confirmed issue. Give the user a one-command replay and source locations. Explain why a finding changed or disappeared. Include a compact mode for agents and a full mode for maintainers.

| Surface | Required behavior |
|---|---|
| Summary | Verdict, compared inputs, required checks, findings by severity, uncertainty, affected requirements, time and budget |
| Diff | Changed symbols, source lines on both revisions including deletions, badges for observed behavior, sensitivity, lost protection and stale evidence |
| Finding detail | Before/after/reverted behavior, test matrix, witness, rule and policy origins, confidence, normalization, reproduction, proposed correction and residual uncertainty |
| Comparisons | Original versus simplified version, best checkpoint, drift timeline, metrics with compatible denominators, actual costs and missing data |
| Coverage | Requirements, supported capabilities, ignored files, incomplete scopes and untested interactions. Filter by package, rule, owner, status, severity and new versus existing |
| Operations | Copy safe replay command, export sanitized case, inspect suppression rationale, change visible evidence level and print a readable report |

Design a quiet, high-contrast developer tool with readable diffs, familiar Git path notation and compact tables. Use semantic labels plus icons. Color is supplementary. Support light/dark, keyboard navigation, visible focus, screen readers, reduced motion, narrow mobile width, long paths, large diffs, empty states, missing data and malformed input. No external scripts, fonts, telemetry, dynamic execution of stored code, or unrestricted file links. Export a small relocatable directory for oversized runs and label truncated inline views. Keep terminal escape sequences out of untrusted content.

**AC-10.** Programmatically compare verdicts, IDs and counts across outputs. Use Playwright on desktop and narrow viewports to inspect the zero case, keyboard filters, source spans, deletion-only change, copy fallback, empty baseline, partial run and 10k-finding fixture. Open offline with all network disabled. Confirm malicious-looking fixture text renders literally.

### BH-11 · Existing-harness integration and subscription boundary

The harness owns the model, reasoning level, authentication, subscription, workspace permissions, context and billing. BlindHunk must work when it cannot read any provider credential. Never open provider token stores, copy OAuth data, proxy model traffic, depend on private APIs, start another paid CLI session, request a BlindHunk key, elevate permissions, silently change models or fall back to a billable endpoint. No direct LLM client in 1.0. Inherit the active host session for model work. Additional reasoning and repair can consume the user's existing allowance. State this before enabling automation. Disabled model work and local CI issue zero model requests.

One-time opt-in enables the following behavior per trusted project.

1. On task start capture the starting snapshot and obtain a scoped brief when the host exposes it. Distinguish a new task, clarification, ordinary question, resume, cancellation and nested agent. Do not retain complete conversations by default.
2. Before coding, return relevant local helpers, contracts, architecture, expected checks and possible omitted consumers. Use bounded context. Avoid re-injecting unchanged instructions or competing with another workflow manager.
3. On material edits, debounce and coalesce fast checks by snapshot, support incremental indexing, queue deep work outside latency-sensitive callbacks and cancel stale runs. File writes through arbitrary tools still appear in the final tree diff.
4. At a supported completion event, for a changed coding task only, reuse matching evidence or run a bounded check. Surface outstanding confirmed issues in the same session. If the callback cannot wait, expose a pending run and retrieval tool. Never create an unbounded “wait” conversation. No active work means no unsolicited agent turn.
5. Native agent tools and optional local MCP must expose equivalent read, run and replay actions within the same trust constraints. CLI JSON is the shared fallback and CI interface. A skill describes usage, scope and interpretation. Automatic checks must not depend solely on the model remembering to invoke a tool.

| Host | Required deliverable | Version-specific behavior to verify |
|---|---|---|
| OpenAI Codex | Native plugin with skill, hooks, tool bridge and trust instructions | Use supported session/tool events and `Stop` feedback. A block decision requests continuation. Respect trust, structured output, interruption and stop-loop controls |
| Claude Code | Plugin manifest, skill, hooks and optional MCP | Use `SessionStart`, relevant tool hooks and `Stop`. Honor `stop_hook_active` and distinguish user cancellation, background tasks and nested agents |
| Pi | TypeScript extension and tool/command registrations | Collect context before start, observe tools, request continuation at `agent_before_settle` when supported. Treat `agent_settled` as notification only |
| Oh My Pi (OMP) | OMP-tested TypeScript extension and plugin package | Use `session_stop` on compatible releases, verify continue/context payload and timeouts. Do not assume Pi lifecycle parity or use `agent_end` as a blocking hook |
| OpenCode | Server plugin, session context, command and tools | Use supported V2 session/tool hooks and a guarded session prompt or explicit repair command. Prompt transformation alone is not a stop gate. Version-gate V1 support |
| Cursor | Native hooks or supported plugin plus rules/skill bridge | Test supported pre-tool and stop follow-up events, skip unavailable clients and prevent continuation loops |
| Gemini CLI | Extension, command and documented before/after hooks | Map actual event and reason fields, honor hook deadlines, report capability gaps |
| GitHub Copilot CLI | Plugin or recognized hook configuration with skill/tool bridge | Verify supported lifecycle events separately from hosted Copilot. Never pretend a session-end notice enforces a stop |
| Other hosts | Portable skill, namespaced CLI and optional MCP stdio tools | Publish a capability manifest and a working manual verify path with no completion-hook claim |

These names are starting points for compatibility tests. Before coding against a host, check the installed API and current official docs, record the tested versions, minimum supported version, OS, trust model, events, continuation semantics, limitations and fallback. Never write speculative config. Unknown versions fail gracefully to supported operations. Where a host cannot resume automatically, leave an explicit action and enforce required checks independently in CI.

Native packages must handle install, doctor, upgrade, disable, uninstall, version negotiation and compatibility with other extensions. Support profile selection and per-project overrides. Detect duplicate integrations and reused event IDs. Namespace every command. With Ponytail or Superpowers active, disable duplicate guidance where configured, preserve their commands, elect one follow-up owner and run BlindHunk verification independently. With DevRites active, export evidence to the requested artifact without editing approved scope or initiating another lifecycle.

**AC-11.** For each named host prove installation, discovery, handling of a clean session, an edit, finding delivery, repair or documented fallback, interruption, two simultaneous sessions, unsupported version, timeout, coexistence and clean uninstallation. Record actual host version and a sanitized transcript from a real supported installation alongside deterministic adapter tests. For the five primary hosts prove same-session access without giving BlindHunk credentials. A missing live host is a blocked gate for its claimed support. Never spend live credits without authorization.

### BH-12 · Semantic review, bounded repair and efficiency

Separate three independent dimensions. Execution profile controls allowed resources, check depth controls work selection and automation controls what gets applied. A deep scan cannot grant model or write permission.

| Profile | Model work | Default action |
|---|---|---|
| `local` | None | Static inspection and authorized deterministic execution. Propose patches, no autonomous edits |
| `standard` | Active host only when integrated | Incremental checks and feedback for relevant confirmed findings. Respect host write approvals |
| `deep` | Active host, optional explicitly enabled fresh context | Wider probes, selected alternate solution, behavior and design review |
| `strict` | Approved host capabilities only | Required unknowns block. Additional reviewers only when enabled and budgeted |
| `ci` | None | Trusted policy, immutable inputs, reproducible artifact and exit code. No interactive changes |

A fresh-context reviewer sees the approved task, selected related code, contracts, diff and objective results. Exclude the author's rationale and unrelated conversation. Prefer a supported read-only host subtask. If unavailable, report the gap. A second opinion from the same model can repeat the same error. Review business meaning, maintainability, readability, scope, convention fit, overengineering, appropriate reuse, compatibility and observability. Require a concrete location, rationale and possible check. Semantic findings alone remain advisory.

For automatic repair, send a short typed packet with a finding ID, evidence, minimal input, expected behavior if established, allowed scope, preserved tests, proposed action, replay instructions and remaining budget. The host edits within its own permissions. The core itself never accepts arbitrary generated commands. Offer deterministic patch previews for safe formatting/import changes and approved test additions. Preview any policy, contract or dependency change separately. The repairer cannot approve exceptions, rewrite an oracle or mark itself verified.

Default budget is at most three repair requests per task including retries, at most one optional fresh reviewer when explicitly enabled and no speculative background model calls. Stop on user interrupt, missing permission, repeated identical failure without progress, oscillating snapshots, exhausted time or budget, unsupported host or task change. Suppress nested callbacks and duplicated continuations. Persist state across restarts. On success rerun affected checks and final required checks on the actual resulting tree. On failure return remaining findings, best comparable checkpoint and next safe action. A user can always stop.

Show avoidable repeated work with observed counts. Distinguish actual usage from estimates. If a host exposes no billing or quota information, show unknown. Never trigger a paid provider fallback on exhausted subscriptions. Limit default injected feedback to 5 prioritized findings and 4 KiB plus opaque local references to the full report. Never misrepresent a partial list as complete.

**AC-12.** Simulate successful repair, unchanged retries, oscillation, quota exhaustion, missing tools, stale evidence, concurrent host callbacks, an attempted policy weakening, a clean no-op and manual abort. Exactly one continuation per eligible snapshot and no model call after interrupt. The strict gate and the local-only path work with no configured model.

### BH-13 · Verified Simplification

Identify risky complexity and needless duplication from the real delta. Prefer an existing helper, native capability or installed dependency. Try safe mechanical proposals when semantics are established. For design alternatives, request at most one candidate by default through the host on explicit invocation or enabled deep policy. Never ask a provider directly. Without a harness compare an explicitly supplied alternative, emit a proposal or run mechanical candidates.

Use separate immutable base, original and alternative snapshots. Freeze requirements and the union of relevant compatible tests before evaluating. Preserve test-strength checks, retained failure cases, public contract probes and a separate validation sample. If a candidate modifies its tests, report them separately and use the same trusted judging inputs on both. Validate candidate-specific cases against the other implementation when compatible. Investigate disagreements and missing validations before ranking.

Prioritize mandatory contracts, stable correctness, coverage of obligations, protection against known defects, compatibility and hard budgets. Then compare architectural violations, complexity distribution, dependency count, scope, repetition, readability assessment and measured runtime. Show tradeoffs when neither dominates. Recommend only under published decision rules. Never select by LOC alone, suppress dissenting evidence, or certify mathematical equivalence from sampling. Produce a reviewable patch and rerun after explicit application.

**AC-13.** Compare an unnecessary new service against reuse of a local helper. Recommend the simpler equivalent-on-tested-cases candidate. Reject a shorter version that drops error handling. Report a counterexample to an apparently interchangeable helper and an honest tie on conflicting metrics. Prove user changes survive.

### BH-14 · Best State Tracking and cost controls

Capture session-start state and deduplicated checkpoints at meaningful verification boundaries. Preserve source, tests, configuration and task versions plus scoped changes since the user's starting tree. Store private local snapshots with explicit retention and size limits. Exclude secrets, ignored data and private logs by default. Label a snapshot incomplete when exclusions affect reproducibility.

Compare only candidates under the same relevant requirements, check plan and coverage. Re-evaluate old candidates against newly discovered obligations before selecting. A new failure, weakened suite, lost required coverage or unacceptable complexity increase must be visible. Never auto-stop just because tests passed twice. Prefer a previously verified state only under the published ranking. Offer a diff, create a recovery branch or generate a selective patch. Require explicit permission before changing the worktree. Preserve unrelated edits and the index. On drift, refuse destructive replacement and show a three-way recovery.

Report redundant invocations, repeated failing fingerprints, improvements per iteration, known runner time, cache reuse and actual token/cost data only when supplied by the host. Distinguish estimates, unavailable data and measured use. Enforce bounded attempts, model call count where observable and wall-time budgets. Do not invent subscription balances or savings.

**AC-14.** In a five-checkpoint session, identify a valid third revision when later changes regress. Re-rank after a new requirement. Simulate a user edit before restoration and prove it survives. No restore is automatic. Recovery works after process interruption and a host change. A repeated failure stops within the configured budget.

### BH-15 · Regression Memory and project contracts

Persist an approved case as a portable versioned artifact with stable ID, originating issue or commit, component, valid domain, minimized sanitized input, expected output or predicate, fixture references, previous evidence, owner, review status and supersession reason. Store reviewed contracts in `.blindhunk/contracts/`. Keep private captures outside repository control. Allow explicit import, export, review, supersede, retire, explain and replay. No silent policy promotion by a model.

Mine local fix history on request. Exclude broad or ambiguous changes from automatic promotion. Test a proposed guard on a known bad revision and a known good revision, then reintroduce the applicable defect in an isolated candidate. Test an equivalent refactor when possible. Reject vacuous and implementation-bound tests. If the historical version cannot run, preserve the proposal and missing proof. Replaying a case must work across coding hosts without the original chat.

**AC-15.** Import a historical bug, validate and approve a portable guard, switch the host and catch recurrence after a rename. Retire the contract with explicit reason and audit trail. A bundled fixture containing a synthetic secret cannot export the secret.

### BH-16 · Language, framework and repository coverage

Ship a machine-readable capability matrix per language, runner, package and version. Every listed row has a working adapter at the specified depth for 1.0. Test actual supported combinations in fixture repositories. Label unsupported combinations and unavailable dependencies. Never advertise identical semantics across ecosystems.

| Required depth | Languages and tools | Acceptance surface |
|---|---|---|
| Full | JavaScript, TypeScript, JSX, TSX. Oxc, TypeScript API, ESLint or Oxlint as configured, Vitest and Jest, fast-check, StrykerJS or built-in mutation operators | All core static checks, quality trends, graph, both runners, per-test mapping, suite matrix, mutations, generated inputs, minimization, behavior replay, checkpoint selection and repair |
| Full | Python. AST/LibCST, Ruff, configured mypy or pyright, pytest and unittest, Hypothesis, coverage.py, Python mutation adapter | Same full surface including import isolation, async examples, fixtures and deterministic seeds |
| Deep | Go. go/packages, go test JSON, native coverage/fuzz fixtures and race checks where supported | Typed graph, native diagnostics, suite matrix, targeted mutations, contract and behavior replay, historical guard, concurrency test |
| Deep | Ruby. Prism, RuboCop, RSpec and Minitest, Rails, SimpleCov where applicable | Dynamic-resolution fallbacks, test matrix, built-in mutations, contract replay, query/transaction/serialization and Sidekiq fixtures |
| Deep | Rust. Cargo metadata, Clippy, cargo test/nextest, proptest, cargo-mutants or built-in mutations | Workspace-aware graph, test matrix including colocated tests, targeted faults, behavior and contract replay |
| Integrated | Java and Kotlin with Gradle/JUnit, Java with Maven, C# with dotnet test, PHP with Composer/PHPUnit, Swift with SwiftPM, C++ with CMake/CTest | Each has syntax indexing, import or target graph, applicable integrity and quality rules, real build/test diagnostic ingestion, baseline-to-candidate comparison, report and explicit deep capability limits |
| Cross-cutting | SQL migrations, OpenAPI/JSON Schema, manifests, CI YAML, Dockerfiles and Markdown | Detect contract, dependency, documentation and policy changes, link to owning package and relevant checks |

Include a mixed repository fixture with a Python or Ruby API, TypeScript client, generated schema and shared queue contract. Validate npm, pnpm and Yarn workspace detection, Python src layouts, Go modules, Bundler, Cargo workspaces and nested package roots. Respect existing runtime version files, lockfiles, task runners, local executables and ignore rules within the execution trust model. Missing a runner never silently removes an obligation.

**AC-16.** Each declared adapter runs a real positive, negative and unsupported-version case. Generate the published support table from conformance artifacts. Show a transitive cross-language API regression, missing tool, partial workspace failure, in-source Rust tests, Ruby dynamic dispatch fallback and clean cache invalidation after shared configuration changes.

### BH-17 · Performance, concurrency and CrossVersion

Use separate functional and performance verdicts. Compare controlled workloads, equal fixtures, warm-up, repeated interleaved runs and pinned runtime settings. Record samples, median, spread, effect size, uncertainty, machine class, resource limits and a predeclared absolute and relative regression budget. Increase samples or return inconclusive when noise masks effect. Never assert a speedup from one run. Compare latency, throughput, allocations, resident memory, query plans/counts, connection use, bundle and startup size where available. Normalize per operation. Detect N+1 by changing cardinality, distinguish constant query counts from linear growth. Inspect query plans without modifying live databases.

Validate idempotency, retry behavior, duplicate side effects, queue ordering, transaction consistency, cleanup and concurrent access with controlled schedulers, parallel fixtures or native tools. Preserve seeds and traces. Report actual observed failures separately from heuristic indicators.

Implement CrossVersion as an independent subcommand and selectable check. In disposable resources test old producer/old consumer, new/new, old/new and new/old, including queued legacy messages, retries, renamed fields, defaults, old cache/session formats, API schemas and typed clients. Provide real adapters for Sidekiq, Celery and BullMQ, isolated Redis fixtures and PostgreSQL migration rehearsal. Exercise old app with migrated data, new app during compatible staged rollout, and previous app after candidate writes. Do not equate rollback safety with running a destructive down migration. Distinguish rollout directions required by deployment policy. Provide an actionable staged transition when incompatible.

**AC-17.** Detect an introduced N+1 on 1, 10 and 100 records, a duplicate notification under retry, a deterministic concurrent-update bug and an incompatible job argument in each queue adapter. Rehearse a failing old-app/new-schema combination and a safe expand/migrate/contract sequence. No external traffic or persistent service mutation. A noisy timing fixture cannot create a blocking speed claim.

### BH-18 · Parallel worktrees and interaction checks

Support explicit selection of task snapshots, local refs, worktrees and proposed integration order. Build synthetic merge candidates using temporary repositories with no changes to user refs, index or files. Test individual states, informed pairs and requested stacks. Use impacted API, schema, shared configuration, event and consumer edges to prioritize non-overlapping edits. Record untested combinations and cost. Distinguish textual conflict, incompatible contract, confirmed merged-only failure and unknown environment. Narrow the interacting set when feasible.

**AC-18.** Two independently green branches with no textual conflict fail after one changes a payload and the other relies on its old format. Identify both contributors and give a reproducible combined case. A three-branch test under a low budget lists skipped combinations. Cancellation leaves all original worktrees and refs intact.

### BH-19 · Policy, CI, plugins and distribution

The trusted policy resolves required checks, scopes, thresholds, suppressions, runtimes, budgets, accepted comparison directions, external tools and permitted actions. Protection established outside the candidate cannot be weakened inside it. In CI use a trusted base revision and runner definition. The proposed policy appears as a separate reviewable diff. For greenfield installs start in inspection mode until trusted settings exist. Validate configuration against a versioned schema. Display effective values and their origins. Unknown safety-critical settings fail closed.

Ship versioned GitHub Actions and GitLab CI templates, read-only local pre-commit and pre-push integrations, staged checks, CI annotations, SARIF, JUnit, job summary and exportable offline reports. Test PR merge bases, target updates and synthetic merge candidates. Explain required status-check configuration. Keep report generation separate from optional authenticated publication. Default CI permissions are read-only. Never post comments without an explicit configured action. Use no external service for the core.

Provide declarative repository checks and a versioned plugin SDK with example rule, language adapter and host bridge. Use explicit capability manifests for filesystem, process, network and model actions. Untrusted plugins are inert until approved outside the candidate. Validate frames and bound worker resources. One crashing optional worker cannot erase other results. Missing required worker coverage is inconclusive.

Build native release candidates for Linux x86_64 and arm64, macOS Apple Silicon and x86_64, and Windows x86_64. Test native installation, path handling, cancellation, local reports, offline execution and supported isolation modes. Provide documented WSL2 behavior. Ship versioned archives, npm launcher with matching platform package, Homebrew formula, PyPI wrapper, shell completions, container image recipe and source build. No hidden postinstall project edits or automatic network updater. Verify registry name ownership and availability before claiming any public install command works. Retain the `blindhunk` executable even if the package must be scoped.

**AC-19.** On clean systems install from local artifacts, verify the binary version and hashes, run the demo and untrusted audit offline and uninstall. Test CI using isolated fixture projects, changed policy, expired suppression, untrusted fork, no tests, output redaction, plugin error and deterministic merge gating. Verify package contents, license notices, SBOM, documented upgrade and rollback. A missing signing credential blocks the signing claim, not the remaining local packaging work.

## 4. Contracts to freeze before adapter implementation

The following surfaces are normative. Evaluate effective policy and verdict in the core once. Every host and reporter consumes the same result. Design internal schemas for additive evolution. Document migrations and compatibility for each public major version.

### 4.1 Command reference

| Command | Required effect |
|---|---|
| `blindhunk demo [--runtime native\|python\|typescript]` | Run the three-stage case, demonstrate the regression and remediation. Exit success only if observed outcomes match the expected demonstration |
| `blindhunk init [--dry-run]` | Detect the project, preview personalized defaults and write confirmed project settings |
| `blindhunk install [--host codex,claude-code,pi,omp,opencode] [--scope project]` | Preview and install selected adapters transactionally. Support `update` and `uninstall` with the same selectors |
| `blindhunk doctor [--fix]` | Read-only readiness and compatibility report by default. Preview repairs, require explicit apply for changes |
| `blindhunk audit [--history 100] [--deep]` | Whole-project quality and architecture audit, historical trends and optional authorized experiments. The fast path must not execute past commits |
| `blindhunk verify [--base REF] [--head REF] [--staged] [--deep]` | Evaluate a worktree, index, revision pair or scoped task under policy. Provide `--merge-base` and `--paths` with documented incompatibilities |
| `blindhunk verify --worktrees A,B [--order A,B]` | Test individual and joint candidates in isolated temporary locations |
| `blindhunk impact [--symbol NAME]` | Explain changed graph, reuse candidates, unmodified consumers and test selection |
| `blindhunk requirements import FILE`, `requirements status` | Capture task criteria with provenance and show coverage. Reconcile only explicit approved revisions |
| `blindhunk explain FINDING`, `blindhunk replay CASE` | Explain evidence, validate prerequisites and rerun a stored case. Distinguish re-render from re-execution |
| `blindhunk simplify --verify [--candidate REF]` | Compare original and alternate implementations without overwriting user work |
| `blindhunk repair [--run ID] [--dry-run]` | Return a bounded repair packet to the host or emit it locally when no active adapter exists. A dry run never changes state or starts model work |
| `blindhunk history`, `blindhunk checkpoints` | Show trends and comparable verified states. Include `checkpoints diff ID` and `checkpoints restore ID --preview` with explicit apply and drift protection |
| `blindhunk contracts list`, `contracts mine`, `contracts replay` | Manage versioned memory, including `propose`, `approve`, `import`, `export`, `supersede` and `retire` with policy checks |
| `blindhunk crossversion --base REF --head REF` | Run selected queue, schema, API and rollback scenarios under isolated execution |
| `blindhunk report --run ID --format html --output PATH` | Render retained data. Support `--html` shorthand, Markdown, JSON, SARIF and JUnit where applicable |
| `blindhunk ci --base REF --head REF` | Enforce a trusted, noninteractive plan for exact revisions, export evidence and return a stable exit code |
| `blindhunk config explain`, `rules list`, `plugins list` | Explain effective settings, rule origin, coverage, installed plugins, trust and compatibility |
| `blindhunk cache stats`, `cache prune`, `data export`, `data purge` | Inspect and control local storage. Preview destructive actions and require explicit scope and confirmation |
| `blindhunk bridge`, `blindhunk mcp --stdio`, `blindhunk watch` | Serve the bounded host protocol, MCP tools or optional local file watcher. Never launch a remote listener by default |

Command groups in this table share the `blindhunk` prefix. Require `--help`, `--version`, `--no-color` and machine-readable errors. Support `--format json` with `--json` alias, `--output`, `--profile`, `--offline`, `--budget`, `--no-input` and explicit configuration selection where applicable. Reject mixed staging and head selection and unresolved revisions. If only `--base` is supplied compare with the current working tree. A host task defaults to its captured starting snapshot. Output paths must be user-selected or safe private defaults. Never overwrite unrelated files.

### 4.2 Configuration example

Implement this minimal complete valid example, defaults for omitted fields and separate trusted local runner mappings. Applying the profile cannot authorize execution by itself. A bare `verify` outside a connected host retains deterministic functionality. MCP is an optional transport. `auto` means use an available configured adapter, never discover a model credential.

```toml
schema_version = 1

[core]
profile = "standard"
local_first = true
telemetry = false
incremental = true
baseline = "new-and-worsened"

[ai]
provider = "harness"
model = "inherit"
direct_api = false
fallback_to_paid_api = false
fresh_context = "on-demand"

[integration]
native = true
hooks = true
skills = true
mcp = "auto"
followup_owner = "auto"

[quality]
enabled = true
architecture = true
reuse = true
complexity = true
dead_code = true
integrity = true
dependencies = true

[verification]
test_matrix = true
mutations = "targeted"
behavior = "targeted"
requirements = true
performance = "risk-based"
crossversion = "risk-based"
seed = 42

[repair]
enabled = true
max_iterations = 3
max_extra_reviewers = 0
stop_on_no_progress = true
recheck_after_changes = true

[budgets]
fast_ms = 2000
standard_ms = 60000
deep_ms = 600000
max_workers = 4
max_mutants_per_run = 50
max_probe_inputs_per_symbol = 100
feedback_bytes = 4096

[policy]
block_confirmed_regressions = true
block_approved_rule_violations = true
block_confirmed_protection_loss = true
require_complete_mandatory_checks = true
semantic_findings = "advisory"

[report]
terminal = true
retain_days = 30
include_source_by_default = false
```

Store optional team defaults at `.blindhunk.toml` in the root. The CLI must explain applied precedence. Built-in safety restrictions and trusted organization/CI policy are ceilings on permissions and floors on required checks. Approved repo settings refine them. Private user settings and invocation flags may tighten restrictions. A local preference may override display options. Reject unauthorized relaxation and disallow direct model/provider configuration in this release. Suppressions need rule, narrow scope/fingerprint, reason, approver, creation and expiration, with an owner and review record. Expired and overly broad suppressions must be visible.

### 4.3 Evidence and stable data model

Use JSON Schema 2020-12 for public records. Give each schema a stable version, required fields and explicit handling for new optional fields. Publish TypeScript types from the schemas. Use UTC for audit timestamps, monotonic clocks for runtime budgets, normalized project-relative paths and one-based source lines. Include byte offsets and explicitly convert editor positions when needed.

| Entity | Minimum data and invariants |
|---|---|
| Repository / Snapshot | Repository and worktree IDs, root alias, revision identity or dirty snapshot, files and modes, Git base, test and source digests, inclusion rules, completeness |
| Task / Requirement | Source, human-visible text, task revision, stable criterion ID, authority, scope, oracle, status, evidence links and supersession |
| Run / Plan | Parent run, host and session pseudonym, version, base/head and starting snapshot, environment, tool versions, policy digest, selected checks, reason, trust, budgets, seeds and effective exclusions |
| Observation | Check ID, inputs, isolated environment ID, actual command template and sanitized argv, result type, test IDs, collection counts, attempts, duration, exit state, artifacts, freshness and error classification |
| Finding | Stable fingerprint independent of line drift, rule version, category, severity, certainty, origin, source and test spans, old/new status, requirements, evidence IDs, remediation and applicable suppression |
| Witness / Fault | Validated input domain, seed, minimal example, normalization, base/head/control results, operator or historical edit, repetition counts, test sensitivity and replay recipe |
| Contract / Checkpoint | Owner, approved scope, origin and revision, dependencies, expected property, evaluation history, repair attempt and comparison eligibility |
| Verdict | Exact selected scope, mandatory completeness, independent flags for blocking findings and unknown checks, exit code, reasons, omissions, follow-up owner and sanitized artifact references |

Store immutable observations and derive conclusions via versioned policy. Approval records are separate from generated findings. Validate all foreign references and refuse reuse when identity cannot be established. Compare normalized semantic output across identical runs, excluding timestamps, durations, random run IDs and machine-local paths. Do not promise deterministic timing or semantic model output.

Example compact **finding projection** for the retry fixture. The full run envelope owns snapshots and observation details. Use opaque IDs rather than shell content for actions.

```json
{
  "schema_version": 1,
  "id": "finding-retry-zero",
  "rule": "BH.BEHAVIOR.PRESERVE",
  "severity": "error",
  "certainty": "confirmed",
  "location": { "path": "src/retries.py", "line": 2 },
  "requirement_ids": ["retry-preserve-zero"],
  "evidence_ids": ["old-suite-on-head", "zero-control", "zero-replay"],
  "witness": {
    "case_id": "retry-zero",
    "args": [0],
    "base": 0,
    "candidate": 3,
    "reverted": 0
  },
  "message": "Explicit zero now schedules three retries.",
  "repair": {
    "scope": ["src/retries.py", "tests/test_retries.py"],
    "actions": ["preserve_explicit_zero", "restore_exact_assertion"]
  }
}
```

### 4.4 Decision semantics

A check records `pass`, `fail`, `inconclusive`, `not_run`, `not_applicable`, `cancelled` or `stale`. Findings additionally classify evidence as confirmed, observed, heuristic or semantic. Unavailable evidence cannot prove absence. A valid `not_applicable` must name its scope rule. Required checks that did not run, were skipped without a valid exclusion, are stale or have contradictory data prevent a passing verdict.

| Exit | Overall state | Meaning |
|---|---|---|
| 0 | PASS or WARN | All mandatory checks satisfied. WARN includes disclosed advisory findings, optional unknowns or unchanged debt |
| 1 | FAIL | Confirmed applicable violation under effective policy, including a trusted hard threshold or known failing requirement |
| 2 | INCONCLUSIVE | Missing execution capability, ambiguous required oracle, stale snapshot, unsupported mandatory adapter, unresolved timeout, nondeterminism or incomplete required proof |
| 3 | ERROR | Invalid invocation/configuration, protocol corruption or internal error. Report what could still be established |
| 130 | CANCELLED | User interruption. Stop children, never send a repair continuation |

Use precedence CANCELLED, ERROR, FAIL, INCONCLUSIVE, WARN, PASS. Preserve every secondary reason. An independent confirmed failure remains visible alongside incomplete tests. If the run's candidate identity is stale, prior violations are historical only. An informational command exits successfully when its stated operation completes and reports the referenced verification status separately. Map host-specific hook responses separately from CLI codes. In particular a CLI `2` must never accidentally trigger a host continuation.

Never block solely because an agent authored a file, an LLM dislikes a design, a mutation survives, a line lacks coverage, a historical partner did not change, or a score moved without a valid policy. Classification must identify who set the requirement and what actually failed. An explicit trusted architectural rule or deterministic quality budget may block even when all tests pass.

### 4.5 Portable contract example

An approved contract can be evaluated without its original agent session. Resolve the symbolic target through the registered language adapter and a trusted local binding. The file cannot nominate an executable. A candidate may propose a new revision, but editing the text, setting a field or writing a reviewer's name never creates approval. The trust decision binds the canonical contract revision outside the candidate.

```toml
schema_version = 1
id = "retry-preserve-zero"
revision = 1
owner = "platform"
target = "retry_policy.retries"
requirement = "Explicit zero disables retries."
kind = "examples"
scope = ["src/retries.py"]
severity = "error"

[[examples]]
args = [0]
expected = 0

[[examples]]
args = [5]
expected = 5
```

Register a separate transformation contract for values above five. Implement at least one generated bounded-integer preservation example and a queue replay example in the contract SDK. Validate duplicate identifiers, precedence, stale approval, removed targets, generator bounds, mismatched types, schema migration and conflict between preservation and transformation predicates. A missing required binding produces an explicit incomplete result.

### 4.6 Agent, worker and extension protocols

Use version negotiation and bounded UTF-8 JSON Lines over stdio for the internal host bridge. Separate this from the MCP standard transport. Support request IDs, protocol major, host name/version, capability flags, project alias, session/task IDs, event sequence, snapshot ID, deadline, cancelled state and parent event. Reject oversized or duplicate write proposals. Return an explicit action, summary, references and optional typed repair request. Normalize native events into `task_started`, `brief_updated`, `changes_observed`, `before_finish`, `cancelled` and `closed` only when applicable. Do not infer completion from an idle UI alone.

```json
{
  "protocol": 1,
  "request_id": "evt-17",
  "session_id": "local-session-1",
  "task_id": "retry-cap",
  "snapshot_id": "candidate-1",
  "action": "request_repair",
  "verdict": "FAIL",
  "finding_ids": ["finding-retry-zero"],
  "remaining_repairs": 2,
  "message": "Preserve explicit zero. Restore the exact assertion and rerun the recorded case."
}
```

Provide at least `blindhunk_status`, `blindhunk_context`, `blindhunk_impact`, `blindhunk_verify`, `blindhunk_findings`, `blindhunk_explain`, `blindhunk_replay`, `blindhunk_compare` and `blindhunk_repair_plan` through MCP or native tools. Status and query tools must be read-only. Running code requires the same scoped approval and isolation as the CLI. Accept typed identifiers and validated project-relative scopes only. No arbitrary shell, filesystem, provider or policy-write tool. Paginate large results, deduplicate concurrent jobs and support cancellation.

External rule workers declare ID, version, schema, supported languages and checks, execution trust, resource limits, determinism and required inputs. A trusted registry maps IDs to executables outside the candidate. A worker returns observations with source spans and supporting artifacts. Only the core resolves the final verdict. Verify process cleanup and forward compatibility with an old reader and new optional fields.

## 5. Delivery sequence and product-level acceptance

Use the following owner map as the default. These are milestones, never a fixed number of slices. Preserve stable anchor ownership when splitting a row. Subdivide by unambiguous subcriteria, record the mapping and order in DevRites and reference prior contracts. If a capability needs an earlier component, record that dependency. Do not copy every requirement into every context window.

| Milestone | Initial scope owner | Exit demonstration |
|---|---|---|
| M01 · blindhunk-demo | `BH-01`, `AC-01` | Run the three-stage case through a real CLI. Pin evidence, trust and verdict contracts |
| M02 · blindhunk-snapshots | `BH-02`, `AC-02` | Worktree, staged, revision and task snapshot identity. Correct invalidation and recovery |
| M03 · blindhunk-execution | `BH-03`, `AC-03` | Real isolated process runs, no unauthorized execution, failure and cancellation paths |
| M04 · blindhunk-doctor | `BH-04`, `AC-04` | Reversible setup, explicit trust, capability discovery and safe audit entry |
| M05 · blindhunk-graph | `BH-05`, `AC-05` | Queryable impact, reuse and targeted test selection |
| M06 · blindhunk-quality | `BH-06`, `AC-06` | Quality deltas, all static rule families and architectural drift |
| M07 · blindhunk-intent | `BH-07`, `AC-07` | Versioned requirements, preservation rules and coverage map |
| M08 · blindhunk-tests | `BH-08`, `AC-08` | Cross-run matrix, support-file and assertion attribution, restored test strength |
| M09 · blindhunk-behavior | `BH-09`, `AC-09` | Minimal witnesses, grouped reversion and mixed-change attribution |
| M10 · blindhunk-report | `BH-10`, `AC-10` | Interactive Trust Map and stable machine-readable artifacts |
| M11 · blindhunk-hosts | `BH-11`, `AC-11` | Native bridges and real installation matrix. Prioritize Codex, Claude Code, Pi, OMP and OpenCode |
| M12 · blindhunk-repair | `BH-12`, `AC-12` | End-to-end bounded repair, operator controls, clean cancellation and fresh review |
| M13 · blindhunk-simplify | `BH-13`, `AC-13` | Compare alternatives against held-out behavior and code-quality constraints |
| M14 · blindhunk-checkpoints | `BH-14`, `AC-14` | Preserve a better earlier result and recover safely after drift |
| M15 · blindhunk-memory | `BH-15`, `AC-15` | Approve a historical guard and replay it in another harness |
| M16 · blindhunk-languages | `BH-16`, `AC-16` | Full coverage of the language matrix. Existing adapters are rechecked as integrated surfaces |
| M17 · blindhunk-runtime | `BH-17`, `AC-17` | Controlled performance, concurrency, queue and deployment rehearsals |
| M18 · blindhunk-integration | `BH-18`, `AC-18` | Reproduce an interaction failure in otherwise green worktrees |
| M19 · blindhunk-distribution | `BH-19`, `AC-19` | Trusted CI, policy, SDK, local distribution artifacts and upgrade paths |
| M20 · blindhunk-evaluation | `BH-20`, `AC-20` | Measured performance, independent validation set and transparent results |
| M21 · blindhunk-release | `BH-21`, `AC-21` | Assembled-product proof and release readiness. Include all predecessor surfaces |

Assign each public contract in `4 to the first workspace implementing that operation. M01 owns shared identifiers and verdict semantics, M07 owns portable requirement contracts, M02 persistence and caching, M03 trust enforcement, M04 configuration and setup, M10 report projections, M11 host protocol and M19 worker protocol, CI and release packaging. Earlier workspace fixtures may exercise a subset. Remaining behavior must have an explicit subsequent owner. Early language adapters are introduced where used. M16 adds missing per-language requirements and owns the conformance matrix. M04 tests the installer on real minimal adapters. The full host inventory belongs to M11. M11 proves delivery and explicit handoff before M12 adds automated repair. Keep early implementations executable with controlled fixtures and extend their production coverage in the later owners.

For a new repository, the first build must make the CLI and one real controlled fixture runnable before building the full graph, HTML UI or agent adapters. After the first milestone, repeat its integration tests as production runner, snapshot and protocol components replace the original narrow paths. Maintain a single code path for real and demo judgments in the assembled product.

### BH-20 · Performance, evaluation and distribution readiness

Build a repeatable reference benchmark, fixture generator, machine-readable result files, local human-readable report and methodology. Record exact hardware, OS, CPU mode, tool versions, cache state, sample count, corpus digest, per-case budgets and failure counts. Measure startup separately from toolchain preparation and external tests. No invented measurements or universal performance claims.

| Workload | Acceptance target on the reference runner |
|---|---|
| Binary installation and first result | From locally available package, offline, native demo and basic diagnosis within 30 seconds. Measure cold download separately |
| Cold static audit | 1,000 source files, roughly 100k nonblank lines, one JS/TS and Python workspace. First useful diagnosis within 30 seconds |
| Warm incremental static check | Five changed ordinary files, at most 250 changed lines, small affected graph. p95 under 1 second |
| Host overhead | Warm no-change hook p95 under 250 ms, no additional model call. Long jobs never exceed the host deadline |
| Standard and deep plans | Default soft execution budgets 60 seconds and 10 minutes. Record cutoff, skipped work and incomplete obligations. No automatic PASS at timeout |
| Focused large repository | 10k files, approximately one million lines, 4 workers. Target peak core RSS below 1.5 GiB excluding child toolchains. Report child memory separately |
| Report | 10k findings, usable initial summary and responsive filtered views on reference desktop. Render first summary within 2 seconds after local load |
| Deterministic output | Ten repeated equivalent runs on fixed inputs yield identical normalized judgments and IDs. No duplicate continuations |

Use a Linux x86_64 reference runner with 4 dedicated CPU cores, 16 GiB RAM and an SSD. Pin a concrete runner before measuring. Use at least 30 runs for latency percentiles after explicit warmup, disclose cold runs separately. Additionally test macOS arm64 and Windows for regressions. Publish raw data, variance, environment exceptions and failed attempts. A missed budget requires remediation or an explicit recorded product decision. Do not silently downgrade the benchmark.

Build an open, license-compatible benchmark with at least 100 reproducible historical changes across at least 10 projects for the primary languages, containing both confirmed regressions and legitimate changes. Separate curated, historical, seeded, synthetic and generated cases. Freeze train/tuning and held-out project partitions, record chronology, redact private content, deduplicate near-identical cases and prevent future solution/test leakage. A historical fix must not be used both to tune and to independently validate the same rule. Use isolated execution and pinned snapshots. Keep a small offline smoke corpus in the repository and a reproducible manifest for larger licensed fixtures.

- Measure per-family precision, recall against labeled cases, false blocks per 100 clean PRs, missed regressions, unknown rate, time to actionable result, lost and restored protection, requirement fulfillment, review time and resource cost. Report denominators, confidence intervals, missing data and classification disagreements. A human-authored PR is not automatically a negative example.
- For default blocking diagnostic families target at least 95% precision on the held-out labeled corpus, at least 30 independently adjudicated positive predictions per family before statistical promotion and at least 80% recall on the relevant seeded must-catch set. Publish uncertainty. Report the exact trusted-policy checks and hard contract failures separately. Do not suppress low-confidence findings to inflate a score. A detector lacking evidence stays advisory and leaves any promised default enforcement gate open.
- Include matched evaluation tracks for the same harness alone, with Ponytail, with Superpowers, with BlindHunk and with Ponytail plus BlindHunk, where compatible. Use identical initial states, task definitions, model settings and agent budgets, randomized order, fresh sessions, multiple trials and hidden evaluation tests. Separate static patch replay from agent-in-the-loop improvement. Record unsupported pairings. Never infer intent or rank “honesty” from commit trailers.
- Deliver the harness, local smoke runs, benchmark data and reproducible commands. Live paid evaluations require explicit consent and budgets. If unavailable, label that track unrun and make no superiority claim. Marketing evidence is optional. Actual required technical tests and real adapter validation remain mandatory.

**AC-20.** From a clean checkout reproduce the smoke set, independently run the held-out evaluation and latency budgets, inspect excluded cases and regenerate the results page. Include at least one regression missed by a baseline, one correct PR that superficially resembles a violation and documented misses by BlindHunk. When the measured corpus lacks such a case, disclose zero observed and use an explicitly labeled seeded example for the demonstration. Neither failed installs nor inconclusive runs may vanish from the report.

### BH-21 · Final release candidate

Deliver all source, dependency pins, license and notices, reproducible development environment, native binaries and adapter packages, policies, schemas, migrations, fixture repositories, all check engines, language conformance tests, offline interactive reports, CI examples, release scripts and complete documentation. Provide a contribution guide, rule-author guide, threat model, privacy and deletion guide, compatibility matrix, known limitations, troubleshooting, migration and rollback guides, security reporting guidance, changelog and tested examples.

The README must show one verified install route, the runnable green-PR case, reading a witness, restoring protection, using an existing subscription through the host, checking a repository without a model, and removing the integration. Include a short reproducible terminal demo or recording generated from real output, a sanitized report and methodology. Avoid publication claims until actually published.

Required assembled-product journeys:

| ID | Scenario | Evidence required |
|---|---|---|
| E2E-01 | Fresh install → Doctor → offline native demo → uninstall | Cold timings, verdicts of each stage, file ownership and clean removal |
| E2E-02 | Existing harness → brief → edit → confirmed regression → same-session repair → proof | Sanitized events per primary host, no provider credentials, token/usage source or unknown, one loop owner |
| E2E-03 | Existing large repo with old debt → new cycle and duplicated logic → safer simplification | Baseline delta, preserved public behaviors, rejected unsafe alternative and measured quality changes |
| E2E-04 | Tests and mocks change together → hidden loss of protection → restore | Matrix, fault ID, old and new detection, isolated control and replay |
| E2E-05 | Agent overshoots a good version → new task constraint → compare checkpoints | Revalidated state, incomplete ranking when appropriate and no clobbered user edits |
| E2E-06 | Regression memory exported from one host → detected in another → CI replay | Sanitized portable artifact, provenance, migration and identical case outcome |
| E2E-07 | Multi-worktree interaction → conflicting contracts → isolated deployment rehearsal | Individual and combined results, old and new reader/writer matrix and resource cleanup |
| E2E-08 | Missing tool, incomplete history, timeout, flaky suite or cancellation | Actionable non-pass status per required check, safe cleanup and zero unexpected follow-ups |
| E2E-09 | Untrusted fork changes policy and test configuration | Base policy retained, isolated run or explicit refusal, no credentials or external requests |
| E2E-10 | Head changes after verification → CI and report refresh | Stale result rejected, current snapshot rechecked, deterministic cross-format IDs |
| E2E-11 | No model, unavailable network, missing optional analyzer | Useful local output, disclosed coverage, no installation or model fallback |
| E2E-12 | Two workflow plugins installed, concurrent sessions and partial upgrade | No duplicate prompts, independent state, successful rollback and preservation of foreign settings |

**AC-21.** Reconcile the entire ownership map with the final candidate manifest. Run all assembled journeys on packaged artifacts and re-prove invalidated earlier evidence. Verify capability matrices from actual results, inspect CLI and HTML output, check permissions, performance, documentation, package installation and rollback. Record residual risks, incomplete surfaces, external approvals still required and precise reproduction commands. Return a release-level NO-GO if mandatory scope or proof remains missing. Do not present a milestone pass or an unanswered review as product completion.

## 6. Required handoff format

At each real stop, record the authoritative workspace and cursor, completed and remaining PRD anchors, implemented user-visible behavior, affected files, checks run, exact revision and evidence locations, skipped checks and reasons, next safe action and any necessary human decision. At final readiness provide a compact product report with these sections.

1. **What ships** — exact artifact set and supported host, language and OS versions.
2. **How to try it** — commands verified against built packages, starting with the local demo.
3. **What was proven** — mapped criteria, real run counts, measured results, negative controls and product journeys.
4. **What remains unknown** — unsupported combinations, unavailable services, non-reproducible or inconclusive evidence and optional live evaluations.
5. **How to recover** — disable, uninstall, recover a snapshot, revert an integration and purge private data.
6. **Release decision** — assembled-product readiness with sources, no unauthorized public action.

## 7. Primary references for implementation

Validate against installed versions and pin the revisions actually used in adapter conformance records. Documentation may change. Verify interface behavior independently before accepting a feature.

- [DevRites overview](https://devrites.com/docs/), [source and workflow commands](https://github.com/ViktorsBaikers/DevRites), [Autocomplete](https://github.com/ViktorsBaikers/DevRites/blob/main/pack/.claude/skills/rite-autocomplete/SKILL.md), [continuation and release guidance](https://github.com/ViktorsBaikers/DevRites/blob/main/pack/.claude/skills/rite-plan/reference/slicing.md)
- [Codex hooks](https://developers.openai.com/codex/hooks/), [Codex plan usage](https://help.openai.com/en/articles/11369540-using-codex-with-your-chatgpt-plan), [Claude Code hooks](https://code.claude.com/docs/en/hooks)
- [Pi extensions](https://docs.pi.dev/latest/extensions), [Oh My Pi extensions](https://omp.sh/docs/extension-authoring), [OpenCode server plugins](https://opencode.ai/docs/build/plugins/server)
- [Cursor hooks](https://cursor.com/docs/agent/hooks), [Gemini CLI hooks](https://geminicli.com/docs/hooks/reference/), [GitHub Copilot hooks](https://docs.github.com/en/copilot/reference/hooks-reference)
- [MCP specification](https://modelcontextprotocol.io/specification/latest), [Rust SDK](https://github.com/modelcontextprotocol/rust-sdk), [Oxc parser](https://docs.rs/oxc_parser/), [Git worktrees](https://git-scm.com/docs/git-worktree), [GitHub Actions trust boundaries](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target)
- [Hypothesis](https://hypothesis.readthedocs.io/), [fast-check](https://fast-check.dev/), [Stryker](https://stryker-mutator.io/), [GitLab multi-version compatibility](https://docs.gitlab.com/development/multi_version_compatibility/)
- [Ponytail](https://github.com/DietrichGebert/ponytail), [Fallow](https://fallow.tools/docs/integrations/agents/), [Proofcheck](https://github.com/bhaskargurram-ai/proofcheck) and [CounterPatch](https://github.com/kirilkirkov/counterpatch) are compatibility and evaluation references. Do not assume feature parity or superiority.

**Begin execution.** Read the product contract, inspect the target repository and installed DevRites workflow, establish ownership and dependencies for the full sequence, then implement the first runnable acceptance case through the authorized lifecycle. Keep going through all recorded continuations within authorized limits. The product-level gate in BH-21 determines completion.


