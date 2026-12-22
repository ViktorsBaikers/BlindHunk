//! `blindhunk demo prepare`, the one networked step, and what isolated runs share with it: the
//! `<cache>/deps/<runtime>/<key>` layout, the isolated mappings and the run of an adapter's
//! invocation in the OCI backend.

use std::io;
use std::path::{Path, PathBuf};

use blindhunk_runner::oci::images::{self, Image};

#[cfg(unix)]
pub(crate) use unix::lacking;
#[cfg(unix)]
pub use unix::{apply, mapping};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Runtime {
    Python,
    Typescript,
}

/// A step's title and the argv it runs in the container.
type Step = (&'static str, &'static [&'static str]);

impl Runtime {
    fn name(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Typescript => "typescript",
        }
    }

    fn image(self) -> &'static Image {
        match self {
            Self::Python => &images::PYTHON,
            Self::Typescript => &images::NODE,
        }
    }

    /// The reviewed files a preparation reads; the lockfile comes last.
    fn files(self) -> &'static [&'static str] {
        match self {
            Self::Python => &["requirements-dev.txt"],
            Self::Typescript => &["package.json", "package-lock.json"],
        }
    }

    fn installs(self) -> &'static [Step] {
        match self {
            Self::Python => &[
                (
                    "create the venv",
                    &["/usr/local/bin/python", "-m", "venv", "/deps/venv"],
                ),
                (
                    "install the hash-pinned requirements",
                    &[
                        "/deps/venv/bin/python",
                        "-I",
                        "-m",
                        "pip",
                        "install",
                        "--require-hashes",
                        "--only-binary=:all:",
                        "--no-deps",
                        "--no-cache-dir",
                        "-r",
                        "/lock/requirements-dev.txt",
                    ],
                ),
            ],
            Self::Typescript => &[(
                "npm ci",
                &[
                    "/usr/local/bin/npm",
                    "ci",
                    "--ignore-scripts",
                    "--no-audit",
                    "--no-fund",
                ],
            )],
        }
    }

    /// The checked-in directory of this checkout that holds the lockfile.
    pub fn source(self) -> PathBuf {
        let raw = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/retry")
            .join(self.name());
        raw.canonicalize().unwrap_or(raw)
    }

    fn remedy(self) -> String {
        format!("blindhunk demo prepare --runtime {} --apply", self.name())
    }
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| {
        let gone = if path.parent().is_some_and(|dir| !dir.is_dir()) {
            "; the checkout this binary was built from is gone: rebuild blindhunk in your checkout with `cargo build --release --locked`"
        } else {
            ""
        };
        let why = format!("cannot read {}: {e}{gone}", path.display());
        io::Error::new(e.kind(), why)
    })
}

fn lockfile(runtime: Runtime, source: &Path) -> PathBuf {
    source.join(runtime.files().last().copied().unwrap_or_default())
}

/// 16 hex characters of BLAKE3 over the image reference and the lockfile bytes.
pub fn deps_key(image: &str, lockfile: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher
        .update(image.as_bytes())
        .update(&[0])
        .update(lockfile);
    hasher.finalize().to_hex()[..16].to_owned()
}

pub fn deps_dir(cache: &Path, runtime: Runtime, key: &str) -> PathBuf {
    cache.join("deps").join(runtime.name()).join(key)
}

/// `command` with the program named as the user called it, so that it can be typed back.
pub fn as_called(command: &str) -> String {
    let program = std::env::args_os()
        .next()
        .and_then(|p| p.into_string().ok());
    let program = program.filter(|p| !p.is_empty());
    let program = program.as_deref().unwrap_or("blindhunk");
    let program = crate::render::cell(&crate::render::shell_word(program));
    command.replacen("blindhunk demo", &format!("{program} demo"), 1)
}

/// What `apply` would do. Spawns nothing and writes nothing.
pub fn preview(runtime: Runtime, source: &Path, cache: &Path) -> io::Result<String> {
    let path = lockfile(runtime, source);
    let lock = read(&path)?;
    let image = runtime.image().reference;
    let target = deps_dir(cache, runtime, &deps_key(image, &lock));
    let mut out = format!(
        "image: {image}\nlockfile: {}\nlockfile blake3: {}\ntarget: {}\n",
        path.display(),
        blake3::hash(&lock).to_hex(),
        target.display()
    );
    for (_, argv) in runtime.installs() {
        out.push_str(&format!("install: {}\n", argv.join(" ")));
    }
    out.push_str("nothing changed\n");
    let next = as_called(&runtime.remedy());
    out.push_str(&format!("to prepare, run: {next}\n"));
    Ok(out)
}

/// Whether the requirement names a URL or a path that is not a wheel: `--only-binary` does not hold
/// for those, so pip would build one from source.
fn builds_from_source(entry: &str) -> bool {
    if entry.starts_with('-') {
        return entry.starts_with("-e") || entry.starts_with("--editable");
    }
    let words: Vec<&str> = entry
        .split_whitespace()
        .take_while(|word| !word.starts_with(['-', ';', '#']))
        .collect();
    let requirement = words.join(" ");
    let named = requirement.split(';').next().unwrap_or_default();
    let file = named.split('[').next().unwrap_or_default().trim_end();
    let file = file.to_ascii_lowercase();
    // What pip takes for an archive when a file of that name is there.
    const ARCHIVES: [&str; 12] = [
        ".whl", ".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz", ".xz", ".txz", ".lz", ".tlz",
        ".lzma",
    ];
    if named
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" -_.,[]()<>=!~*+".contains(&b))
        && !named.starts_with('.')
        && !ARCHIVES.iter().any(|end| file.ends_with(end))
    {
        return false;
    }
    let Some((location, before)) = words.split_last() else {
        return false;
    };
    let scheme = location
        .split_once(':')
        .map(|(head, _)| head.rsplit('@').next().unwrap_or_default());
    // pip reads the file name from the path, so a query or fragment ending in `.whl` names nothing.
    let path = location.split(['?', '#']).next().unwrap_or_default();
    let file = path.rsplit('/').next().unwrap_or_default();
    // An escaped `/` would hide the real name, and pip takes `x.tar.whl` for a tar archive.
    let wheel = file.strip_suffix(".whl").is_some_and(|stem| {
        stem.bytes().any(|b| b != b'.')
            && !stem.to_ascii_lowercase().ends_with(".tar")
            && !stem.to_ascii_lowercase().contains("%2f")
    });
    !wheel
        || before.iter().any(|word| word.contains(['/', ':']))
        || scheme.is_some_and(|s| !["http", "https", "file"].contains(&s))
}

/// Why the first refused requirement of a pip requirements file is refused: it pins no hash, or
/// pip would build it from source. Physical lines are joined at a trailing `\` as pip joins them,
/// and comments never count.
fn unhashed(requirements: &str) -> Option<String> {
    let mut entry = String::new();
    // pip ends a line where Python's `splitlines` does, or a second requirement would hide in one.
    let requirements = requirements.replace("\r\n", "\n");
    let ends = [
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    for line in requirements.split(ends).chain([""]) {
        let line = line.trim();
        let comment = line.starts_with('#');
        let line = line.split(" #").next().unwrap_or_default().trim_end();
        if !comment {
            if let Some(part) = line.strip_suffix('\\') {
                entry.push_str(part);
                continue;
            }
            entry.push_str(line);
        }
        let done = std::mem::take(&mut entry);
        let done = done.trim();
        if builds_from_source(done) {
            return Some(format!(
                "`{done}` names a URL or a path that is not a .whl file"
            ));
        }
        if !done.is_empty() && (done.starts_with('-') || !done.contains("--hash=")) {
            return Some(format!("`{done}` pins no --hash="));
        }
    }
    None
}

/// `sha512-` and the base64 of its 64 bytes. npm installs unchecked what it cannot parse.
fn sha512(hash: &str) -> bool {
    hash.strip_prefix("sha512-")
        .and_then(|base64| base64.strip_suffix("=="))
        .is_some_and(|base64| {
            base64.len() == 86
                && base64
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        })
}

/// Why a `package-lock.json` must not be installed: it lists no `packages` to check, or a registry
/// entry has an `integrity` other than space-separated `sha512` hashes. The root and links have
/// none by design.
fn unverified(lockfile: &[u8]) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_slice(lockfile).unwrap_or_default();
    let Some(packages) = doc["packages"].as_object() else {
        return Some("it lists no `packages`".into());
    };
    packages
        .iter()
        .find(|(path, entry)| {
            path.contains("node_modules/")
                && entry["link"] != true
                && !entry["integrity"]
                    .as_str()
                    .is_some_and(|hashes| hashes.split(' ').all(sha512))
        })
        .map(|(path, _)| format!("`{path}` has no integrity of the form `sha512-<base64>`"))
}

#[cfg(unix)]
mod unix {
    use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use blindhunk_core::report::ErrorClass;
    use blindhunk_repo::store::redact::redact_url;
    use blindhunk_repo::store::{Location, Store};
    use blindhunk_runner::oci::{self, PREPARED_STAMP};
    use blindhunk_runner::outcome::{RunResult, Termination};
    use blindhunk_runner::plan::{Arg, Caps, ImageRef, Input, Plan, PlanKind, RunnerMapping, Tier};

    use super::{
        Runtime, as_called, deps_dir, deps_key, images, lockfile, read, unhashed, unverified,
    };
    use crate::render;
    use crate::runtime::{self, exec};

    /// A build downloads, so it gets longer than a run.
    const BUILD_LIMIT: Duration = Duration::from_secs(600);

    fn stamp(image: &str, lock: &[u8]) -> String {
        format!("{image}\n{}\n", blake3::hash(lock).to_hex())
    }

    fn prepared(dir: &Path, image: &str, lock: &[u8]) -> bool {
        fs::read(dir.join(PREPARED_STAMP)).is_ok_and(|s| s == stamp(image, lock).as_bytes())
    }

    /// The isolated mapping of `runtime`. The runner refuses it, with the remedy, until the
    /// dependencies of this image and lockfile are prepared under `cache`.
    pub fn mapping(runtime: Runtime, cache: &Path) -> io::Result<RunnerMapping> {
        let lock = read(&lockfile(runtime, &runtime.source()))?;
        let image = runtime.image().reference;
        let mut deps = deps_dir(cache, runtime, &deps_key(image, &lock));
        // The runner only asks whether the stamp is there: one naming something else must not pass.
        if deps.join(PREPARED_STAMP).exists() && !prepared(&deps, image, &lock) {
            deps.push("stale-stamp");
        }
        let program = match runtime {
            Runtime::Python => "/deps/venv/bin/python",
            Runtime::Typescript => "/usr/local/bin/node",
        };
        Ok(RunnerMapping {
            id: runtime.name().into(),
            program: program.into(),
            image: Some(ImageRef(image.into())),
            deps: Some(deps),
            remedy: runtime.remedy(),
        })
    }

    /// What to change before the next `--apply`, by what the failure says.
    pub fn advice(why: &str) -> &'static str {
        let has = |signs: &[&str]| signs.iter().any(|s| why.contains(s));
        if has(&["permission denied while trying to connect"]) {
            "let your user use the Docker socket (join the `docker` group, which is root-equivalent)"
        } else if has(&[
            "connect to the docker API",
            "Cannot connect to the Docker daemon",
        ]) {
            "start Docker so that `docker version` succeeds"
        } else if has(&["cannot pull"]) && why.ends_with("No such file or directory (os error 2)") {
            "install Docker 29 or newer so that `docker version` succeeds"
        } else if has(&["ENOSPC", "Disk quota exceeded"])
            || why.to_ascii_lowercase().contains("no space left on device")
        {
            "free disk space for Docker and the cache directory"
        } else if has(&["cap of an installation step"]) {
            "restore the reviewed lockfile of the checkout, or report the cap if the lockfile is unchanged (no option raises it)"
        } else if has(&["nothing was installed"]) {
            "restore the reviewed lockfile of the checkout"
        } else if has(&["checkout this binary was built from is gone"]) {
            "rebuild blindhunk from your current checkout"
        } else if has(&[
            "cannot pull",
            "reached its time limit",
            "ConnectionError",
            "ReadTimeoutError",
            "Temporary failure in name resolution",
            "ENOTFOUND",
            "EAI_AGAIN",
            "ETIMEDOUT",
            "ECONNRE",
        ]) {
            "check the network and the registry (containers get no proxy from the Docker client configuration)"
        } else if has(&["/deps/venv/bin/python` exited"]) {
            "fix what pip reported above; if it could not download, check the network and the registry"
        } else if has(&["/npm` exited"]) {
            "fix what npm reported above; if it could not download, check the network and the registry"
        } else {
            "fix what is named above"
        }
    }

    /// Builds the dependencies of `source`'s lockfile into the cache; returns the exit code.
    pub fn apply(
        runtime: Runtime,
        source: &Path,
        location: &Location,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> u8 {
        match install(runtime, source, location, err) {
            Ok(target) => {
                let _ = writeln!(out, "prepared: {}", target.display());
                let name = runtime.name();
                let next = as_called(&format!("blindhunk demo --runtime {name} --tier isolated"));
                let _ = writeln!(out, "now run: {next}");
                0
            }
            Err(_) if runtime::cancel_requested() => {
                let _ = writeln!(err, "cancelled; nothing was prepared");
                130
            }
            Err(why) => {
                // Docker's and the installers' own words may name a URL with a login.
                let why = redact_url(&why);
                let _ = writeln!(err, "error: {}", render::cell(&why));
                let next = as_called(&runtime.remedy());
                if !why.contains(&next) {
                    let _ = writeln!(err, "remedy: {}, then run {next}", advice(&why));
                }
                2
            }
        }
    }

    fn install(
        runtime: Runtime,
        source: &Path,
        location: &Location,
        err: &mut dyn Write,
    ) -> Result<PathBuf, String> {
        let mut files = Vec::new();
        for name in runtime.files() {
            files.push((*name, read(&source.join(name)).map_err(|e| e.to_string())?));
        }
        let lock = &files.last().ok_or("no lockfile")?.1;
        let refused = match runtime {
            Runtime::Python => unhashed(&String::from_utf8_lossy(lock)),
            Runtime::Typescript => unverified(lock),
        };
        if let Some(why) = refused {
            let path = lockfile(runtime, source);
            return Err(format!(
                "refusing {}: {why}; nothing was installed",
                path.display()
            ));
        }
        // Marks `<cache>` as a store directory, so `cache` and `data` commands keep accepting it.
        Store::open(location).map_err(|e| e.to_string())?;
        let image = runtime.image();
        let target = deps_dir(&location.cache, runtime, &deps_key(image.reference, lock));
        let parent = target.parent().ok_or("no parent directory")?;
        let io = |e: io::Error| format!("cannot prepare {}: {e}", parent.display());
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(io)?;
        let _held = exclusive(parent)?;
        // The holder of the lock may have died while this waited, leaving its container running.
        runtime::recover(err);
        runtime::note_recovered(err);
        if prepared(&target, image.reference, lock) {
            // The refusal of a run names this command for a missing image too.
            let announce = || {
                let _ = writeln!(err, "prepare: step 1/1: check or pull the image");
            };
            pull(image, announce).map_err(|why| {
                format!("prepare failed at step 1/1 (check or pull the image): {why}")
            })?;
            return Ok(target);
        }
        // Found now, not after a download that could not be moved there.
        if fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir() && !m.is_symlink()) {
            return Err(format!(
                "{} is not a directory; delete it and run this again",
                target.display()
            ));
        }
        remove_stale(parent).map_err(io)?;
        // Removed on every failure; a killed process leaves it for the next `apply`.
        let work = tempfile::Builder::new()
            .prefix(".tmp-")
            .tempdir_in(parent)
            .map_err(io)?;
        for (name, bytes) in &files {
            write_new(&work.path().join(name), bytes).map_err(io)?;
        }

        let installs = runtime.installs();
        let total = installs.len() + 2;
        let mut begin = |n: usize, title: &str| {
            let _ = writeln!(err, "prepare: step {n}/{total}: {title}");
        };
        let failed = |n: usize, title: &str, why: String| {
            format!("prepare failed at step {n}/{total} ({title}): {why}")
        };
        let title = "check or pull the image";
        begin(1, title);
        pull(image, || ()).map_err(|why| failed(1, title, why))?;
        for (i, (title, argv)) in installs.iter().enumerate() {
            begin(i + 2, title);
            build(runtime, argv, work.path()).map_err(|why| failed(i + 2, title, why))?;
        }
        begin(total, "stamp the result");
        seal(work.path(), &target, &stamp(image.reference, lock))
            .map_err(|e| failed(total, "stamp the result", e.to_string()))?;
        Ok(target)
    }

    /// The lock that keeps two preparations of one runtime apart; released when dropped.
    fn exclusive(dir: &Path) -> Result<File, String> {
        let io = |e: io::Error| format!("cannot lock {}: {e}", dir.display());
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(dir.join(".lock"))
            .map_err(io)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if !runtime::cancel_requested() => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(TryLockError::WouldBlock) => return Err("cancelled".into()),
                Err(TryLockError::Error(e)) => return Err(io(e)),
            }
        }
    }

    /// Only the lock holder calls this, so every `.tmp-*` here was left by a dead preparation.
    fn remove_stale(dir: &Path) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Never follows or replaces what is already there, such as a link a package planted.
    fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.set_permissions(Permissions::from_mode(0o644))?;
        file.write_all(bytes)
    }

    /// Pulls `image` if it is not here, calling `announce` first.
    fn pull(image: &images::Image, announce: impl FnOnce()) -> Result<(), String> {
        let ctx = runtime::context();
        // Asked first: `docker pull` contacts the registry even for an image that is already here.
        let inspect = ["image", "inspect", "--format", "{{.Id}}", image.reference];
        if oci::docker(&ctx, &inspect).is_ok_and(|o| o.code == Some(0)) {
            return Ok(());
        }
        announce();
        oci::pull(&ctx, image).map_err(|e| format!("cannot pull {}: {e}", image.reference))
    }

    /// One networked `Prepare` plan with `deps` read-write at `/deps`.
    fn build(runtime: Runtime, argv: &[&str], deps: &Path) -> Result<(), String> {
        let lock = match runtime {
            Runtime::Python => vec![Input {
                rel: "requirements-dev.txt".into(),
                root: deps.into(),
                source: deps.join("requirements-dev.txt"),
            }],
            Runtime::Typescript => Vec::new(),
        };
        let env = [
            ("PATH", "/usr/local/bin:/usr/bin:/bin"),
            ("LANG", "C.UTF-8"),
            ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
            ("npm_config_update_notifier", "false"),
        ];
        let program = argv.first().copied().unwrap_or_default();
        let plan = Plan {
            kind: PlanKind::Prepare,
            tier: Tier::Isolated,
            mapping: RunnerMapping {
                id: runtime.name().into(),
                program: program.into(),
                image: Some(ImageRef(runtime.image().reference.into())),
                deps: Some(deps.to_path_buf()),
                // Only `prepare` prints this plan's refusals.
                remedy: as_called(&runtime.remedy()),
            },
            argv: argv.iter().map(|a| Arg::Lit((*a).into())).collect(),
            cwd: PathBuf::new(),
            inputs: lock,
            env: env.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
            caps: Caps {
                wall_time: BUILD_LIMIT,
                ..Caps::default()
            },
            artifacts: Vec::new(),
            untrusted_candidate: false,
        };
        judge(program, &exec::run_plan(plan, &runtime::context()))
    }

    /// How one installation step ended. A time limit here is about the download, not about tests.
    pub fn judge(program: &str, result: &RunResult) -> Result<(), String> {
        if let Some(skipped) = result.skipped_inputs.first() {
            return Err(format!(
                "input `{}` was not copied: {}",
                skipped.rel.display(),
                skipped.reason
            ));
        }
        match &result.termination {
            Termination::Exited(0) => Ok(()),
            Termination::Exited(code) => {
                let said = [&result.stderr, &result.stdout].map(|b| String::from_utf8_lossy(b));
                let said = said.iter().find(|s| !s.trim().is_empty());
                let lines: Vec<&str> = said.map_or_else(Vec::new, |s| s.trim().lines().collect());
                // Redacted before the cut, which could drop the `@` that marks a login.
                let tail = redact_url(&lines[lines.len().saturating_sub(3)..].join("\n"));
                let tail: String = tail.chars().take(600).collect();
                Err(format!("`{program}` exited {code}: {tail}"))
            }
            Termination::Refused(refusal) => {
                let told = exec::refusal_of(refusal);
                Err(format!("{}; {}", told.diagnostics.join("; "), told.remedy))
            }
            Termination::Timeout => Err(format!(
                "`{program}` reached its time limit of {} s: the network or the registry is slow",
                BUILD_LIMIT.as_secs()
            )),
            Termination::CapExceeded(cap) => Err(format!(
                "`{program}` was stopped at the {} cap of an installation step",
                exec::cap_of(*cap).1
            )),
            other => Err(exec::ending(result)
                .remedy
                .unwrap_or_else(|| format!("`{program}` ended early: {other:?}"))),
        }
    }

    /// Directories 0755 and files 0644, so uid 65534 can read them; links are left alone.
    fn open_modes(dir: &Path) -> io::Result<()> {
        fs::set_permissions(dir, Permissions::from_mode(0o755))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                open_modes(&entry.path())?;
            } else if kind.is_file() {
                fs::set_permissions(entry.path(), Permissions::from_mode(0o644))?;
            }
        }
        Ok(())
    }

    fn seal(work: &Path, target: &Path, stamp: &str) -> io::Result<()> {
        open_modes(work)?;
        // Written last: a directory without it is never used.
        write_new(&work.join(PREPARED_STAMP), stamp.as_bytes())?;
        // Anything already at the key is not this stamp's build.
        if fs::symlink_metadata(target).is_ok() {
            fs::remove_dir_all(target)?;
        }
        fs::rename(work, target)
    }

    /// Python's errors for a missing network, by the last part of their type's name: `urllib`,
    /// `socket`, `requests` and `urllib3` (also as `pip` vendors them), and the connection errors.
    const PYTHON_NETWORK: [&str; 10] = [
        "URLError",
        "gaierror",
        "ConnectionError",
        "ConnectionAbortedError",
        "ConnectionRefusedError",
        "ConnectionResetError",
        "BrokenPipeError",
        "NewConnectionError",
        "NameResolutionError",
        "MaxRetryError",
    ];
    /// How Node's system errors for a missing network start.
    const NODE_NETWORK: [&str; 3] = [
        "getaddrinfo EAI_AGAIN",
        "getaddrinfo ENOTFOUND",
        "connect ENETUNREACH",
    ];
    const NODE_MODULES: [&str; 2] = ["Cannot find package", "Cannot find module"];

    /// Whether a thrown error's message means a missing network or, with `modules`, a missing
    /// module. Only what starts the message counts: its type, where the runner reports one.
    fn wanting(runtime: &str, said: &str, modules: bool) -> bool {
        // A probe's load error arrives inside the remedy made from it.
        let said = said
            .strip_prefix("fix the fixture source: ")
            .unwrap_or(said);
        if runtime == "python" {
            let kind = said.split(':').next().unwrap_or_default();
            let name = kind.rsplit('.').next().unwrap_or_default();
            let named = PYTHON_NETWORK.contains(&name) || modules && name == "ModuleNotFoundError";
            return named && !kind.contains(' ') || said.starts_with("OSError: [Errno 101] ");
        }
        // A report's message for a whole file has no type; `fetch failed` under another type than
        // `TypeError` is somebody's own error.
        let bare = said.strip_prefix("Error: ").unwrap_or(said);
        matches!(said, "fetch failed" | "TypeError: fetch failed")
            || NODE_NETWORK.iter().any(|start| bare.starts_with(start))
            || modules && NODE_MODULES.iter().any(|start| bare.starts_with(start))
    }

    /// The remedy when an isolated test step failed for want of something: nothing can be fetched
    /// there, so it is a `dependency` problem and `prepare` is where it is solved.
    pub(crate) fn lacking(
        isolated: Option<&RunnerMapping>,
        class: Option<ErrorClass>,
        said: &[&str],
    ) -> Option<String> {
        let mapping = isolated?;
        // In a test body a missing module is the code's own failure; only the network counts.
        let modules = match class? {
            ErrorClass::Collection => true,
            ErrorClass::NonAssertionFailure => false,
            _ => return None,
        };
        said.iter()
            .any(|message| wanting(&mapping.id, message, modules))
            .then(|| mapping.remedy.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused lockfile line is quoted, and no earlier layer has redacted it.
    #[cfg(unix)]
    #[test]
    fn a_login_in_a_refused_lockfile_line_is_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let line = "x @ https://alice:hunter2-sentinel@registry.invalid/x.whl\n";
        for name in Runtime::Python.files() {
            std::fs::write(dir.path().join(name), line).unwrap();
        }
        let location = blindhunk_repo::store::Location {
            data: dir.path().join("data"),
            cache: dir.path().join("cache"),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = unix::apply(Runtime::Python, dir.path(), &location, &mut out, &mut err);
        let err = String::from_utf8(err).unwrap();
        assert!(code == 2 && err.contains("@registry.invalid"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn lockfile_without_hashes_is_refused() {
        let hashed = "# header --hash=x\na==1 ; python_version < '3' \\\n    --hash=sha256:aa \\\n    --hash=sha256:bb\n    # via b\n\nb==2 --hash=sha256:cc  # note\n";
        assert_eq!(unhashed(hashed), None);
        for (text, bad) in [
            ("a==1\n", "a==1"),
            ("a==1 --hash=sha256:aa\nb==2\n", "b==2"),
            ("a==1 # --hash=sha256:aa\n", "a==1"),
            ("a==1 \\\n# cut\n    --hash=sha256:aa\n", "a==1"),
            ("-r other.txt\n", "-r other.txt"),
            (
                "--index-url http://x --hash=sha256:aa\n",
                "--index-url http://x --hash=sha256:aa",
            ),
        ] {
            let why = format!("`{bad}` pins no --hash=");
            assert_eq!(unhashed(text), Some(why), "{text:?}");
        }
        let real = include_str!("../../../fixtures/retry/python/requirements-dev.txt");
        assert_eq!(unhashed(real), None);
    }

    /// `--only-binary` does not hold for a URL or a path, so pip would build any that is no wheel.
    #[test]
    fn direct_references_other_than_wheels_are_refused() {
        for requirement in [
            "x @ http://h/x-1.0.tar.gz",
            "x@https://h/x-1.0.zip",
            "http://h/x-1.0.tar.gz",
            "https://h/x-1.0.tar.gz?f=y.whl",
            "x @ https://h/x-1.0.tar.gz#egg=y.whl",
            "http://h/x-1.0.tar.whl",
            "http://h/x-1.0.tar.gz%2F.whl",
            "file:///t/x-1.0.tar.gz",
            "x @ file:./x-1.0.tar.gz",
            "./x",
            ".",
            "/t/x-1.0.tar.gz",
            "/t/x.tar.gz y.whl",
            "x-1.0.tar.gz",
            "x-1.0.tar.gz[extra]",
            "git+https://h/x.git@v1.whl",
            "x @ git+ssh://git@h/x.git",
            "git@h:o/x.whl",
            "-e ./x",
            "--editable=git+https://h/x.git#egg=x",
        ] {
            let line = format!("{requirement} --hash=sha256:aa");
            let why = format!("`{line}` names a URL or a path that is not a .whl file");
            assert_eq!(unhashed(&line), Some(why), "{requirement:?}");
        }
        let hidden = "a==1 --hash=sha256:aa\rhttp://h/x.tar.gz --hash=sha256:aa\r\n";
        let why =
            "`http://h/x.tar.gz --hash=sha256:aa` names a URL or a path that is not a .whl file";
        assert_eq!(unhashed(hidden).as_deref(), Some(why));
        for requirement in [
            "x @ https://u:p@h/x-1.0-py3-none-any.whl",
            "x@https://h/x-1.0-py3-none-any.whl",
            "http://h/x-1.0-py3-none-any.whl?y=1#sha256=aa",
            "file:///t/x-1.0-py3-none-any.whl ; python_version < '3'",
            "./x-1.0-py3-none-any.whl",
            "x-1.0-py3-none-any.whl",
            "x[a,b] (>=1, <2)",
            "x==1.0+local;python_version >= '3'",
            "x==1\t# http://h/x-1.0.tar.gz",
        ] {
            let line = format!("{requirement} --hash=sha256:aa");
            assert_eq!(unhashed(&line), None, "{requirement:?}");
        }
    }

    #[test]
    fn lock_entries_without_integrity_are_refused() {
        let real = include_bytes!("../../../fixtures/retry/typescript/package-lock.json");
        assert_eq!(unverified(real), None);
        let spared = br#"{"packages":{"":{},"packages/a":{},"node_modules/a":{"link":true}}}"#;
        assert_eq!(unverified(spared), None);
        let good = format!(
            "sha512-{}==",
            "A+/9".repeat(22).get(..86).unwrap_or_default()
        );
        let entry = |integrity: &str| {
            let doc = serde_json::json!({"packages": {"node_modules/a": {"integrity": integrity}}});
            unverified(doc.to_string().as_bytes())
        };
        assert_eq!(entry(&good), None);
        assert_eq!(entry(&format!("{good} {good}")), None);
        for bad in [
            "garbage",
            "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=",
            "",
            "sha512-",
            "sha512-AAAA",
            &good.replace('+', "-"),
            &good.replace("==", ""),
            &good.replace("sha512-", "sha512-A"),
            &format!("{good} sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk="),
            &format!("{good}?x"),
        ] {
            assert!(entry(bad).is_some(), "{bad:?}");
        }
        for (lock, bad) in [
            (r#"{"packages":{"node_modules/a":{}}}"#, "`node_modules/a`"),
            (
                r#"{"packages":{"node_modules/a":{"integrity":""}}}"#,
                "`node_modules/a`",
            ),
            (r#"{"lockfileVersion":1,"dependencies":{}}"#, "`packages`"),
            ("not json", "`packages`"),
        ] {
            let why = unverified(lock.as_bytes());
            assert!(why.is_some_and(|why| why.contains(bad)), "{lock}");
        }
    }

    #[test]
    fn deps_key_binds_image_and_lockfile() {
        let key = deps_key("image", b"lock");
        assert!(
            key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "{key}"
        );
        assert_eq!(key, deps_key("image", b"lock"));
        for other in [
            ("imagf", &b"lock"[..]),
            ("image", b"locl"),
            ("imagel", b"ock"),
        ] {
            assert_ne!(key, deps_key(other.0, other.1), "{other:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_preparation_says_what_to_do_and_which_command() {
        use unix::advice;
        for (why, todo) in [
            (
                "cannot pull x: write /var/lib/docker/x: no space left on device",
                "free disk space",
            ),
            (
                "refusing x: `a==1` pins no --hash=; nothing was installed",
                "restore the reviewed lockfile",
            ),
            (
                "cannot pull x: permission denied while trying to connect to the docker API",
                "Docker socket",
            ),
            (
                "cannot pull x: failed to connect to the docker API at unix:///x",
                "start Docker",
            ),
            (
                "cannot pull x: No such file or directory (os error 2)",
                "install Docker",
            ),
            (
                "`pip` exited 1: OSError: [Errno 28] No space left on device",
                "free disk space",
            ),
            (
                "`/usr/local/bin/npm` reached its time limit of 600 s",
                "network",
            ),
            (
                "cannot pull x: dial tcp: lookup registry: no such host",
                "network",
            ),
            ("`/usr/local/bin/npm` exited 1: npm error", "npm reported"),
            (
                "`/deps/venv/bin/python` exited 1: ERROR: No matching distribution",
                "pip reported",
            ),
        ] {
            let said = advice(why);
            assert!(said.contains(todo), "{why}: {said}");
            assert!(!said.contains("rootless"), "{why}: {said}");
        }
    }

    /// The result of a step that started nothing, for `judge` to read once it is altered.
    #[cfg(unix)]
    fn refused_step() -> blindhunk_runner::outcome::RunResult {
        let mut ctx = crate::runtime::context();
        ctx.os = "windows".into();
        let mapping = unix::mapping(Runtime::Python, Path::new("/nonexistent")).unwrap();
        let plan = blindhunk_runner::plan::Plan {
            kind: blindhunk_runner::plan::PlanKind::Prepare,
            tier: blindhunk_runner::plan::Tier::Isolated,
            mapping,
            argv: Vec::new(),
            cwd: Default::default(),
            inputs: Vec::new(),
            env: Vec::new(),
            caps: Default::default(),
            artifacts: Vec::new(),
            untrusted_candidate: false,
        };
        crate::runtime::exec::run_plan(plan, &ctx)
    }

    #[cfg(unix)]
    #[test]
    fn a_cap_and_a_skipped_input_in_preparation_are_named() {
        use blindhunk_runner::outcome::{Cap, Skipped, Termination};
        let mut result = refused_step();
        result.termination = Termination::CapExceeded(Cap::Memory);
        let why = unix::judge("npm", &result).unwrap_err();
        assert_eq!(
            why,
            "`npm` was stopped at the memory cap of an installation step"
        );
        let todo = unix::advice(&why);
        assert!(
            todo.contains("lockfile") && todo.contains("report"),
            "{todo}"
        );

        result.termination = Termination::Exited(0);
        result.skipped_inputs = vec![Skipped {
            rel: "requirements-dev.txt".into(),
            reason: "a symlink".into(),
        }];
        let why = unix::judge("pip", &result).unwrap_err();
        assert_eq!(
            why,
            "input `requirements-dev.txt` was not copied: a symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_time_limit_in_preparation_speaks_of_the_network() {
        use blindhunk_runner::outcome::Termination;
        let mut result = refused_step();
        result.termination = Termination::Timeout;
        let why = unix::judge("npm", &result).unwrap_err();
        assert!(
            why.contains("network or the registry") && !why.contains("test"),
            "{why}"
        );
        // The 600-character cut ends inside the password: the text is redacted before it.
        let said = "https://alice:hunter2-sentinel@registry.invalid/simple/ refused";
        result.termination = Termination::Exited(1);
        result.stderr = format!("{} {said}", "x".repeat(578)).into_bytes();
        let why = unix::judge("pip", &result).unwrap_err();
        assert!(why.len() > 500 && !why.contains("hunter2"), "{why}");
    }

    #[test]
    fn a_checkout_that_moved_is_named_as_the_cause() {
        let gone = Path::new("/nonexistent/checkout/fixtures/retry/python");
        let why = preview(Runtime::Python, gone, Path::new("/nonexistent")).unwrap_err();
        let why = why.to_string();
        assert!(
            why.contains("rebuild blindhunk") && why.contains("cargo build"),
            "{why}"
        );
    }
}
