use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use blindhunk_core::report::{
    CONTAINMENT_NOTE, CacheComponent, CacheProof, CacheStatus, CacheStore, CheckStatus, Freshness,
    IdentityKind, MatchedFile, Matrix, MatrixCell, Observation, Report, Run, RunCache, RuntimeKind,
    Stage, TrustTier,
};
use blindhunk_core::verdict::{self, EvaluationInput};
use blindhunk_repo::cache::{
    self, Cache, Component, Dep, DependencyProof, Deps, KeyInputs, Lookup,
};
use blindhunk_repo::classify::{Class, classify};
use blindhunk_repo::identity;
use blindhunk_repo::snapshot::{self, Selection, Snapshot};
use blindhunk_repo::store::fingerprint::env_fingerprint;
use blindhunk_repo::store::redact::may_hold_userinfo;
use blindhunk_repo::store::{Location, RunManifest, Store, StoreError};
use blindhunk_runner::outcome::TRUSTED_LOCAL_NOTE;
use clap::ValueEnum;

use self::analyze::{Changes, Evidence, Probed};
use crate::cli::CliError;
use crate::expect;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::fixture::{self, Fixture, FixtureError, FixtureSource, Source};
use crate::runtime::{self, ProbeResult, Runtime};

pub mod analyze;
pub mod diff;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StageKind {
    Broken,
    CodeOnly,
    Restored,
}

impl StageKind {
    pub const ALL: [Self; 3] = [Self::Broken, Self::CodeOnly, Self::Restored];

    pub fn name(self) -> &'static str {
        match self {
            Self::Broken => "broken",
            Self::CodeOnly => "code-only",
            Self::Restored => "restored",
        }
    }

    pub fn production(self) -> &'static str {
        match self {
            Self::Broken => "candidate",
            Self::CodeOnly | Self::Restored => "corrected",
        }
    }

    pub fn suite(self) -> &'static str {
        match self {
            Self::Broken | Self::CodeOnly => "candidate",
            Self::Restored => "restored",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub runtime: RuntimeKind,
    pub stages: Vec<StageKind>,
    pub variant: String,
}

/// Why a run stopped: a bad fixture, a store that could not be opened, or run history that could
/// not be recorded.
#[derive(Debug)]
pub enum RunError {
    Fixture(FixtureError),
    StoreOpen(StoreError),
    History(StoreError),
}

impl From<FixtureError> for RunError {
    fn from(e: FixtureError) -> Self {
        Self::Fixture(e)
    }
}

impl From<RunError> for CliError {
    fn from(e: RunError) -> Self {
        match e {
            RunError::Fixture(e) => e.into(),
            RunError::StoreOpen(e) => {
                let message = format!("run store could not be opened: {e}");
                let mut error = Self::from(e);
                error.message = message;
                error
            }
            RunError::History(e) => {
                let message = format!("run history was not recorded: {e}");
                let mut error = Self::from(e);
                error.message = message;
                error
            }
        }
    }
}

pub fn run_in(opts: &Options, source: &FixtureSource) -> Result<Report, RunError> {
    // The snapshot comes first: whatever `load` reads afterwards that differs from it is caught by
    // the staleness checks, never keyed under the wrong bytes.
    let snapshot = match source.root_path() {
        Some(root) => Some(
            snapshot::resolve(root, &Selection::Directory, None).map_err(|e| {
                FixtureError::new(format!("cannot snapshot the fixture directory: {e}"))
            })?,
        ),
        None => None,
    };
    #[cfg(feature = "test-hooks")]
    pause_before_load();
    let fixture = fixture::load(opts.runtime, &opts.variant, source)?;
    let expected = fixture::load_expected(opts.runtime, source)?;
    let rt = runtime::registry(opts.runtime);
    match (snapshot, source.root_path()) {
        (Some(snapshot), Some(root)) => {
            let mut dir = Directory::open(snapshot, root.to_path_buf(), &*rt, &fixture, &expected)
                .map_err(RunError::StoreOpen)?;
            run_cells(
                &*rt,
                &fixture,
                &expected,
                opts,
                Some(&mut dir),
                IdentityKind::SnapshotV1,
            )
        }
        _ => Ok(run_with(&*rt, &fixture, &expected, opts)?),
    }
}

/// The manifest every cell reads (function, suite path); declared as a dependency of each cell.
const MANIFEST: &str = "fixture.toml";

/// How a directory-source run uses the component cache and the snapshot it was taken from.
struct Directory {
    snapshot: Snapshot,
    root: PathBuf,
    /// Files every cell result rests on and every staleness check covers: the `unknown`-class
    /// files (in every key), the manifest, and the contracts, requirements and expectation
    /// wherever `fixture::load` read them.
    shared: Vec<String>,
    /// The runner and build identity every key carries; `None` when the runner cannot be identified.
    runner_version: Option<String>,
    store: Option<Store>,
    cache: Option<Cache>,
    unavailable: Option<String>,
    env_fingerprint: String,
    /// Dependency paths whose content or mode differs from the snapshot, found so far.
    changed: BTreeSet<String>,
    components: Vec<Tracked>,
}

/// One cell's cache outcome, kept until staleness is known.
struct Tracked {
    check_id: String,
    entry: CacheComponent,
    proof: Option<DependencyProof>,
    /// Set for an executed cell whose result may be stored.
    put: Option<cache::CacheKey>,
}

/// The policy or requirements identity a component's declared dependencies resolve to (DEC-023):
/// empty when it declares no file of that class, so a change there never touches it.
fn effective(deps: &[Dep], snapshot: &Snapshot, class: Class) -> String {
    let declares = deps.iter().any(|d| match d {
        Dep::Class { class: c, .. } => *c == class,
        Dep::Path(p) => classify(p) == class,
    });
    let head = snapshot.record.identities.head.as_ref();
    head.filter(|_| declares)
        .and_then(|ids| ids.0.get(&class))
        .cloned()
        .unwrap_or_default()
}

impl Directory {
    fn open(
        snapshot: Snapshot,
        root: PathBuf,
        rt: &dyn Runtime,
        fixture: &Fixture,
        expected: &Source,
    ) -> Result<Self, StoreError> {
        let mut shared: Vec<String> = snapshot
            .record
            .entries
            .iter()
            .filter(|e| e.class == Class::Unknown)
            .map(|e| e.path.clone())
            .collect();
        let read = fixture.contracts.iter().map(|c| &c.file).chain([
            &fixture.requirements.file,
            &fixture.manifest,
            expected,
        ]);
        shared.extend(read.clone().filter_map(Source::rel).map(str::to_owned));
        shared.sort();
        shared.dedup();
        // What `load` read must be what the snapshot judged: a difference is a change.
        let digests: BTreeMap<&str, Option<&str>> = snapshot
            .record
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.new_digest.as_deref()))
            .collect();
        let changed = read
            .chain(&fixture.productions)
            .chain(&fixture.suites)
            .filter_map(|src| {
                let rel = src.rel()?;
                let want = digests.get(rel).copied().flatten();
                (want != Some(identity::file_digest(src.text.as_bytes()).as_str()))
                    .then(|| rel.to_owned())
            })
            .collect();
        let record = &snapshot.record.root;
        // A store that cannot open also cannot take the run-history row, so it fails the run; only
        // the disposable cache degrades.
        let store = Location::from_env().and_then(|loc| Store::open(&loc))?;
        let (cache, unavailable) =
            match Cache::open(&store, &record.root_id, &record.root_alias, &root) {
                Ok(cache) => (Some(cache), None),
                Err(e) => {
                    eprintln!(
                        "warning: component cache unavailable, every cell will run: {}",
                        crate::render::cell(&e.to_string())
                    );
                    (None, Some(format!("{}: {e}", e.code())))
                }
            };
        let store = Some(store);
        // The evaluator build (this executable) and the resolved runner are key material: a rebuilt
        // evaluator, another interpreter or another runner version must not reuse a result.
        let build = std::env::current_exe()
            .and_then(std::fs::read)
            .map(|b| identity::file_digest(&b));
        let runner = rt.identity().zip(build.ok());
        let env_fingerprint = match (&store, &runner) {
            (Some(s), Some((id, build))) => {
                let mut env = id.env.clone();
                env.push(("blindhunk_build".into(), build.clone()));
                env_fingerprint(s.key(), &env).digest
            }
            _ => String::new(),
        };
        Ok(Self {
            snapshot,
            root,
            shared,
            runner_version: runner.map(|(id, _)| id.version),
            store,
            cache,
            unavailable,
            env_fingerprint,
            changed,
            components: Vec::new(),
        })
    }

    /// Stops using the cache for the rest of the run; results stay correct, only slower.
    fn degrade(&mut self, what: &str, e: &blindhunk_repo::store::StoreError) {
        eprintln!(
            "warning: component cache {what} failed, continuing without it: {}",
            crate::render::cell(&e.to_string())
        );
        self.unavailable.get_or_insert(format!("{}: {e}", e.code()));
        self.cache = None;
    }

    /// The observation of one cell: reused from the cache with its proof, or executed.
    fn cell(
        &mut self,
        rt: &dyn Runtime,
        fixture: &Fixture,
        production: &Source,
        suite: &Source,
    ) -> Observation {
        let (tracked, reused) = self.lookup_cell(rt, production, suite);
        let obs = match reused {
            Some(mut obs) => {
                obs.freshness = Freshness::Reused;
                obs
            }
            None => rt.run_suite(fixture, production, suite),
        };
        self.components.push(tracked);
        obs
    }

    /// Consults the cache for one cell: the tracked component and the stored observation, when reused.
    fn lookup_cell(
        &mut self,
        rt: &dyn Runtime,
        production: &Source,
        suite: &Source,
    ) -> (Tracked, Option<Observation>) {
        let id = format!("{}@{}", suite.name, production.name);
        let check_id = format!("cell:{id}");
        let kind = format!("demo-cell:{id}");
        let (suite_rel, production_rel) = (
            suite.rel().unwrap_or_default(),
            production.rel().unwrap_or_default(),
        );
        let mut entry = CacheComponent {
            component: kind.clone(),
            key: None,
            status: CacheStatus::Executed,
            reason: None,
            proof: None,
        };
        let (Some(cache), Some(runner_version)) = (&self.cache, &self.runner_version) else {
            let why = if self.cache.is_none() {
                "store_unavailable"
            } else {
                "runner_unavailable"
            };
            entry.reason = Some(why.into());
            let tracked = Tracked {
                check_id,
                entry,
                proof: None,
                put: None,
            };
            return (tracked, None);
        };
        let (mut proof, mut put, mut reused) = (None, None, None);
        let deps = vec![
            Dep::Path(MANIFEST.into()),
            Dep::Path(suite_rel.to_owned()),
            Dep::Path(production_rel.to_owned()),
        ];
        let component = Component {
            kind,
            version: 1,
            deps: Deps::Declared(deps.clone()),
        };
        let inputs = KeyInputs {
            runner_version: runner_version.clone(),
            analyzer_version: env!("CARGO_PKG_VERSION").into(),
            command_template: format!("{:?} in-process cell", rt.kind()),
            env_fingerprint: self.env_fingerprint.clone(),
            policy: effective(&deps, &self.snapshot, Class::Policy),
            requirements: effective(&deps, &self.snapshot, Class::Requirements),
            seed: 0,
            coverage_mapping: String::new(),
            variant_binding: vec![
                ("production".into(), production_rel.into()),
                ("suite".into(), suite_rel.into()),
            ],
        };
        match cache::key(&component, &inputs, &self.snapshot) {
            Err(refusal) => entry.reason = Some(refusal.reason().into()),
            Ok(key) => {
                entry.key = Some(key.as_str().to_owned());
                match cache.lookup(&key) {
                    Ok(Lookup::Hit { payload, proof: p }) => {
                        match serde_json::from_slice::<Observation>(&payload) {
                            Ok(obs) if obs.check_id == check_id => {
                                reused = Some(obs);
                                entry.status = CacheStatus::Reused;
                                entry.proof = Some(report_proof(&p));
                                proof = Some(*p);
                            }
                            _ => {
                                entry.reason = Some("corrupt_entry".into());
                                put = Some(key);
                            }
                        }
                    }
                    Ok(Lookup::Miss { reason }) => {
                        entry.reason = Some(reason.as_str().into());
                        put = Some(key);
                    }
                    Err(e) => {
                        self.degrade("lookup", &e);
                        entry.reason = Some("store_unavailable".into());
                    }
                }
            }
        }
        (
            Tracked {
                check_id,
                entry,
                proof,
                put,
            },
            reused,
        )
    }

    fn verify(&mut self, paths: &[&str]) {
        let paths: Vec<String> = self
            .shared
            .iter()
            .map(String::as_str)
            .chain(paths.iter().copied())
            .map(str::to_owned)
            .collect();
        self.changed
            .extend(snapshot::verify(&self.snapshot, &paths));
    }

    /// The paths an observation rests on: its cell's inputs, or every production for a probe,
    /// plus the shared files.
    fn deps_of<'a>(&'a self, fixture: &'a Fixture, check_id: &str) -> Vec<&'a str> {
        let mut paths: Vec<&str> = self.shared.iter().map(String::as_str).collect();
        match check_id
            .strip_prefix("cell:")
            .and_then(|c| c.split_once('@'))
        {
            Some((suite, production)) => {
                let suite = fixture.suites.iter().find(|s| s.name == suite);
                let production = fixture.productions.iter().find(|p| p.name == production);
                paths.extend(suite.into_iter().chain(production).filter_map(Source::rel));
            }
            None => paths.extend(fixture.productions.iter().filter_map(Source::rel)),
        }
        paths
    }

    /// Marks every observation resting on a changed path stale; its matrix cell follows.
    fn mark_stale(
        &mut self,
        fixture: &Fixture,
        observations: &mut [Observation],
        cells: &mut [MatrixCell],
    ) {
        let mut all: Vec<&str> = Vec::new();
        all.extend(
            fixture
                .productions
                .iter()
                .chain(&fixture.suites)
                .filter_map(Source::rel),
        );
        self.verify(&all);
        if self.changed.is_empty() {
            return;
        }
        let paths: Vec<&str> = self.changed.iter().map(String::as_str).collect();
        eprintln!(
            "warning: input changed during run: {}; observations resting on it are stale",
            crate::render::cell(&paths.join(", "))
        );
        for obs in observations.iter_mut() {
            let hit: Vec<String> = self
                .deps_of(fixture, &obs.check_id)
                .into_iter()
                .filter(|p| self.changed.contains(*p))
                .map(str::to_owned)
                .collect();
            if hit.is_empty() || obs.status == CheckStatus::Cancelled {
                continue;
            }
            obs.status = CheckStatus::Stale;
            obs.freshness = Freshness::Stale;
            obs.remedy = Some(format!(
                "input changed during run: {}; rerun",
                hit.join(", ")
            ));
            if let Some(cell) = cells.iter_mut().find(|c| c.observation_id == obs.check_id) {
                cell.status = CheckStatus::Stale;
            }
            if let Some(t) = self
                .components
                .iter_mut()
                .find(|t| t.check_id == obs.check_id)
            {
                // A stale result is neither reused nor stored: no status `reused`, no proof.
                t.entry.status = CacheStatus::Executed;
                t.entry.proof = None;
                t.entry.reason = Some("stale".into());
                t.proof = None;
                t.put = None;
            }
        }
    }

    /// Stores each executed cell that is still sound, then records the run manifest.
    /// A run-history row that cannot be written is an error, never a warning: history is not disposable.
    fn finish(
        &mut self,
        observations: &[Observation],
        run_id: &str,
        started_at: &str,
    ) -> Result<(), StoreError> {
        let worktree_id = self.snapshot.record.root.worktree_id.clone();
        for i in 0..self.components.len() {
            let Some(key) = self.components[i].put.take() else {
                continue;
            };
            let sound = observations
                .iter()
                .find(|o| o.check_id == self.components[i].check_id);
            let Some(obs) = sound.filter(|o| {
                o.freshness == Freshness::Fresh
                    && matches!(o.status, CheckStatus::Pass | CheckStatus::Fail)
            }) else {
                continue;
            };
            // INV-005: URL userinfo never reaches the store. A redacted copy would not be what was
            // executed (test ids could differ), so such a result is not stored at all.
            let executed = serde_json::to_value(obs).expect("observation serializes");
            if may_hold_userinfo(&executed) {
                self.components[i].entry.reason = Some("url_userinfo".into());
                continue;
            }
            let payload = serde_json::to_vec(obs).expect("observation serializes");
            let stored = match self.cache.as_mut() {
                Some(cache) => cache.put(&key, &worktree_id, run_id, &payload),
                None => continue,
            };
            if let Err(e) = stored {
                self.degrade("write", &e);
            }
        }
        self.record(run_id, started_at)
    }

    fn record(&mut self, run_id: &str, started_at: &str) -> Result<(), StoreError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let record = &self.snapshot.record.root;
        let components = self
            .components
            .iter()
            .map(|t| {
                serde_json::json!({
                    "component": t.entry.component,
                    "key": t.entry.key,
                    "status": t.entry.status,
                    "reason": t.entry.reason,
                    "proof": t.proof,
                })
            })
            .collect();
        let manifest = RunManifest {
            run_id: run_id.to_owned(),
            worktree_id: record.worktree_id.clone(),
            session: run_id.to_owned(),
            command: "demo".into(),
            started_at: started_at.to_owned(),
            argv: std::env::args_os()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            env: Vec::new(),
            components,
        };
        store
            .history(&record.root_id, &record.root_alias, &self.root)?
            .record_run(manifest)
    }

    fn report(&self) -> RunCache {
        RunCache {
            store: if self.unavailable.is_some() {
                CacheStore::Unavailable
            } else {
                CacheStore::Available
            },
            reason: self.unavailable.clone(),
            components: self.components.iter().map(|t| t.entry.clone()).collect(),
        }
    }
}

fn report_proof(p: &DependencyProof) -> CacheProof {
    CacheProof {
        source_run_id: p.source_run_id.clone(),
        matched: p
            .matched
            .iter()
            .map(|t| MatchedFile {
                side: format!("{:?}", t.side).to_lowercase(),
                path: t.path.clone(),
                mode: t.mode.clone(),
                blake3: t.digest.clone(),
            })
            .collect(),
    }
}

/// Creates `dir/signal`, then blocks until `dir/<signal>.resume` exists. A run that was not held
/// where its test meant to hold it must fail that test, so giving up ends the process.
#[cfg(feature = "test-hooks")]
fn pause_in(dir: &std::path::Path, signal: &str) {
    use std::time::{Duration, Instant};
    let resume = dir.join(format!("{signal}.resume"));
    std::fs::write(dir.join(signal), b"").expect("test hook: cannot write the pause signal");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !resume.exists() {
        assert!(
            Instant::now() < deadline,
            "test hook: no `{signal}.resume` within 10 s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Lets a test edit an input as the first cell finishes: signals `paused`, resumes on `paused.resume`.
#[cfg(feature = "test-hooks")]
fn pause_after_first_cell(cells_done: usize) {
    if let Some(dir) = std::env::var_os("BLINDHUNK_TEST_PAUSE_DIR")
        && cells_done == 1
    {
        pause_in(&PathBuf::from(dir), "paused");
    }
}

/// Lets a test edit an input between the snapshot and the fixture load: signals `loading`,
/// resumes on `loading.resume`.
#[cfg(feature = "test-hooks")]
fn pause_before_load() {
    if let Some(dir) = std::env::var_os("BLINDHUNK_TEST_PAUSE_LOAD_DIR") {
        pause_in(&PathBuf::from(dir), "loading");
    }
}

/// Total rollback units x probe inputs one run may evaluate (each probe is bounded by the step budget).
const MAX_PROBE_WORK: usize = 8_192;
/// Total bytes of reverted-source copies one run may hold.
const MAX_UNIT_BYTES: usize = 64 << 20;

/// Refuses a fixture whose rollback units would exceed the unit, work or memory bounds, counting
/// them from the diff before any unit text is built or any cell is evaluated.
fn check_rollback_work(fixture: &Fixture) -> Result<(), FixtureError> {
    let (mut units, mut bytes) = (0, 0);
    for name in ["candidate", "corrected"] {
        let changed = fixture.production(name);
        let count = diff::unit_count(fixture.production("base"), changed);
        if count > fixture::MAX_ENTRIES {
            return Err(FixtureError::new(format!(
                "more than {} rollback units between base and {name}",
                fixture::MAX_ENTRIES
            )));
        }
        units += count;
        bytes += count * changed.text.len();
    }
    if units * fixture.probe_args.len() > MAX_PROBE_WORK || bytes > MAX_UNIT_BYTES {
        return Err(FixtureError::new(format!(
            "rollback units ({units}) x probe inputs ({}) exceed the {MAX_PROBE_WORK} work or {} MiB copy limit",
            fixture.probe_args.len(),
            MAX_UNIT_BYTES >> 20
        )));
    }
    Ok(())
}

static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);

/// Demo runs started by this process; lets tests prove a replay never executes one.
pub fn executions() -> usize {
    EXECUTIONS.load(Ordering::Relaxed)
}

pub fn run_with(
    rt: &dyn Runtime,
    fixture: &Fixture,
    expected: &Source,
    opts: &Options,
) -> Result<Report, FixtureError> {
    run_cells(
        rt,
        fixture,
        expected,
        opts,
        None,
        IdentityKind::ProvisionalBlake3,
    )
    .map_err(|e| match e {
        RunError::Fixture(e) => e,
        // No directory means no store, so history is never written here.
        RunError::StoreOpen(e) | RunError::History(e) => FixtureError::new(e.to_string()),
    })
}

fn run_cells(
    rt: &dyn Runtime,
    fixture: &Fixture,
    expected: &Source,
    opts: &Options,
    mut dir: Option<&mut Directory>,
    identity: IdentityKind,
) -> Result<Report, RunError> {
    EXECUTIONS.fetch_add(1, Ordering::Relaxed);
    check_rollback_work(fixture)?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let run_id = format!("run-{:x}-{}", started.as_nanos(), std::process::id());
    let mut observations = Vec::new();
    let mut cells = Vec::new();
    for suite in &fixture.suites {
        for production in &fixture.productions {
            let obs = if runtime::cancel_requested() {
                runtime::cancelled(&production.name, Some(&suite.name))
            } else if let Some(d) = dir.as_deref_mut() {
                d.cell(rt, fixture, production, suite)
            } else {
                rt.run_suite(fixture, production, suite)
            };
            cells.push(MatrixCell {
                cell_id: format!("{}@{}", suite.name, production.name),
                suite: suite.name.clone(),
                production: production.name.clone(),
                observation_id: obs.check_id.clone(),
                passed: obs.tests_passed,
                total: obs.tests_collected,
                failing_test_ids: obs.failing_test_ids.clone(),
                status: obs.status,
            });
            observations.push(obs);
            // Before the check, so an edit reverted before it is seen only by the loaded-bytes check.
            #[cfg(feature = "test-hooks")]
            pause_after_first_cell(cells.len());
            if let Some(d) = dir.as_deref_mut() {
                d.verify(&[
                    suite.rel().unwrap_or_default(),
                    production.rel().unwrap_or_default(),
                ]);
            }
        }
    }

    let probe = |production: &Source| -> ProbeResult {
        if runtime::cancel_requested() {
            runtime::cancelled_probe(&production.name, fixture.probe_args.len())
        } else {
            rt.probe(fixture, production, &fixture.probe_args)
        }
    };
    let mut coverage = Vec::new();
    let mut probes = Vec::new();
    for production in &fixture.productions {
        let result = probe(production);
        observations.push(result.observation);
        coverage.push(result.coverage);
        probes.push(Probed {
            name: production.name.clone(),
            outputs: result.outputs,
        });
    }
    let mut changes = Vec::new();
    for name in ["candidate", "corrected"] {
        let units = diff::rollback_units(
            fixture.production("base"),
            fixture.production(name),
            &fixture.source_path,
        );
        for unit in &units {
            let result = probe(&unit.reverted);
            observations.push(result.observation);
            probes.push(Probed {
                name: unit.reverted.name.clone(),
                outputs: result.outputs,
            });
        }
        changes.push(Changes {
            production: name.into(),
            units,
        });
    }

    if let Some(d) = dir.as_deref_mut() {
        d.mark_stale(fixture, &mut observations, &mut cells);
        d.finish(&observations, &run_id, &rfc3339(started.as_secs()))
            .map_err(RunError::History)?;
    }

    let selected: Vec<StageKind> = StageKind::ALL
        .into_iter()
        .filter(|s| opts.stages.contains(s))
        .collect();
    let evidence = Evidence {
        fixture,
        cells: &cells,
        observations: &observations,
        probes: &probes,
        changes: &changes,
    };
    let stages: Vec<Stage> = selected
        .iter()
        .map(|s| analyze::stage(*s, &evidence))
        .collect();

    let comparison = expect::compare(
        expected,
        &fixture.variant,
        &fixture.variants,
        &cells,
        &observations,
        &stages,
    )?;
    let demo_verdict = verdict::evaluate(&EvaluationInput {
        scope: "demo".into(),
        checks: comparison.checks,
        findings: Vec::new(),
        errors: Vec::new(),
    });
    let execution = rt.execution();
    let containment_note = match rt.kind() {
        RuntimeKind::NativeBuiltin => CONTAINMENT_NOTE,
        RuntimeKind::PythonPytest | RuntimeKind::TypescriptVitest => TRUSTED_LOCAL_NOTE,
    };
    Ok(Report {
        schema_version: 1,
        run: Run {
            run_id,
            tool_version: env!("CARGO_PKG_VERSION").into(),
            started_at: rfc3339(started.as_secs()),
            runtime: rt.kind(),
            variant: fixture.variant.clone(),
            trust_tier: TrustTier::TrustedLocal,
            containment_note: containment_note.into(),
            selected_checks: selected
                .iter()
                .map(|s| format!("stage:{}", s.name()))
                .collect(),
            seed: 0,
            inputs: fixture.inputs(identity),
            cache: dir.map(|d| d.report()),
            execution,
        },
        observations,
        matrix: Matrix { cells },
        stages,
        coverage,
        expectation: comparison.expectation,
        process_exit_code: demo_verdict.exit_code,
        demo_verdict,
        replay: None,
    })
}

/// RFC 3339 UTC from Unix seconds (Hinnant's civil-from-days).
pub(crate) fn rfc3339(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let rem = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}
