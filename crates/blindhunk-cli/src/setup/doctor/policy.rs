//! The `policy` domain: the configuration layers and the approval of the repository file.

use std::path::Path;

use blindhunk_core::doctor::{Fix, Item, Status};
use blindhunk_repo::store::readonly::ReadOnlyStore;
use blindhunk_repo::store::setup::SetupScope;

use super::repo::{rerun, shown_path};
use super::{Ctx, design, item, short, unread_store};
use crate::cli::ErrorCode;
use crate::setup::approval::{self, RepoState};
use crate::setup::config::{self, ConfigError, Effective, Layer, LayerSource, LayerValues};
use crate::setup::paths::RepoRoot;

/// The item of a layer whose file does not load; a file that cannot be read may be a good one.
fn not_loaded(layer: Layer, path: &Path, digest: Option<String>, e: &ConfigError) -> Item {
    let at = shown_path(path);
    let (status, determined, remedy) = if e.code == ErrorCode::IoError {
        let remedy = rerun(format!("make {at} readable"));
        (Status::Unverified, false, remedy)
    } else {
        let remedy = match &e.key {
            Some(key) => format!("fix {key} in {at}"),
            None => format!("fix {at}"),
        };
        (Status::Incompatible, true, remedy)
    };
    Item {
        id: layer.as_str().to_owned(),
        path: Some(at),
        digest,
        ..item(status, determined, short(&e.message), remedy)
    }
}

/// The item of the layer in the file at `path`, and the layer when it loads; `None` without a file.
fn layer_file(layer: Layer, path: &Path) -> Option<(Item, Option<LayerValues>)> {
    let (bytes, digest) = match config::read(path) {
        Ok(read) => read?,
        Err(e) => return Some((not_loaded(layer, path, None, &e), None)),
    };
    let source = LayerSource {
        layer,
        path: Some(path.to_owned()),
        digest: Some(digest.clone()),
    };
    Some(match config::load_bytes(source, &bytes) {
        Ok(values) => {
            let loaded = Item {
                path: Some(shown_path(path)),
                digest: Some(digest),
                ..Item::new(layer.as_str(), Status::Available)
            };
            (loaded, Some(values))
        }
        Err(e) => (not_loaded(layer, path, Some(digest), &e), None),
    })
}

/// The state of the repository file (DEC-047), and its layer while it is applied.
fn repo_layer(
    ctx: &Ctx,
    root: &RepoRoot,
    root_id: &str,
    unsure: Option<&str>,
    stored: bool,
) -> (Item, Option<LayerValues>) {
    let path = root.path.join(approval::FILE);
    let data = ctx.data.as_ref().ok();
    let view = data
        .and_then(|data| ReadOnlyStore::open(data).ok())
        .and_then(|store| store.setup(SetupScope::Project(root_id)));
    // One read gives the state and the layer (DEC-053).
    let (state, layer) = approval::repo_layer(root, view.as_ref(), || ());
    let fault = match data {
        None => Some("the store cannot be located".to_owned()),
        Some(data) => approval::store_fault(data, root_id).unwrap_or_else(|e| Some(e.message)),
    };
    let why = fault.or_else(|| match &state {
        RepoState::Untrusted { why, .. } => why.clone(),
        RepoState::Absent => {
            data.and_then(|d| approval::unread(d, root_id).unwrap_or_else(|e| Some(e.message)))
        }
        RepoState::Applied { .. } | RepoState::Invalid(_) => None,
    });
    let digest = match &state {
        RepoState::Untrusted { digest, .. } | RepoState::Applied { digest } => Some(digest.clone()),
        RepoState::Absent | RepoState::Invalid(_) => None,
    };
    let told = |told: Item| Item {
        id: Layer::Repo.as_str().to_owned(),
        path: Some(shown_path(&path)),
        digest: digest.clone(),
        ..told
    };
    if let Some(remedy) = unsure {
        let why = "the repository root is unknown: see the item `git`";
        return (
            told(item(Status::Unverified, false, why, remedy.to_owned())),
            None,
        );
    }
    if let RepoState::Invalid(e) = &state {
        return (not_loaded(Layer::Repo, &path, None, e), None);
    }
    if let Some(why) = why {
        let (_, remedy) = unread_store(ctx, stored, &format!("roots/{root_id}"));
        return (told(item(Status::Unverified, false, why, remedy)), None);
    }
    match &state {
        RepoState::Absent => {
            let why = "the repository has no configuration";
            let missing = item(Status::Missing, true, why, "blindhunk init".to_owned());
            (told(missing), None)
        }
        RepoState::Applied { .. } => (told(Item::new("", Status::Available)), layer),
        // `Invalid` was told above.
        RepoState::Untrusted { .. } | RepoState::Invalid(_) => {
            let why = "no approval names these bytes";
            let remedy = "blindhunk config approve".to_owned();
            (told(item(Status::Untrusted, true, why, remedy)), None)
        }
    }
}

pub(super) fn policy(
    ctx: &Ctx,
    root: &RepoRoot,
    root_id: &str,
    unsure: Option<&str>,
    stored: bool,
    fixes: &mut Vec<Fix>,
) -> (Vec<Item>, Option<Effective>) {
    let mut items = vec![Item::new(Layer::Builtin.as_str(), Status::Available)];
    let mut layers = Vec::new();
    let mut add = |(item, layer): (Item, Option<LayerValues>)| {
        items.push(item);
        layers.extend(layer);
    };
    if let Some(policy) = &ctx.policy {
        let path = ctx.cwd.join(policy);
        add(layer_file(Layer::Policy, &path).unwrap_or_else(|| {
            let at = shown_path(&path);
            let remedy = format!("write the policy file at {at}, or leave --policy out");
            let missing = Item {
                id: Layer::Policy.as_str().to_owned(),
                path: Some(at),
                ..item(
                    Status::Missing,
                    true,
                    "the policy file does not exist",
                    remedy,
                )
            };
            (missing, None)
        }));
    }
    add(repo_layer(ctx, root, root_id, unsure, stored));
    match &ctx.config_dir {
        Ok(dir) => {
            if let Some(user) = layer_file(Layer::User, &dir.join("config.toml")) {
                add(user);
            }
        }
        Err(_) => {
            let why = "the configuration directory is not located, as `user-runners.toml` says";
            let remedy = rerun("set BLINDHUNK_HOME to an absolute directory".to_owned());
            let unlocated = Item {
                id: Layer::User.as_str().to_owned(),
                ..item(Status::Unverified, false, why, remedy)
            };
            add((unlocated, None));
        }
    }
    // Each refused layer is taken out, so that the next one is judged too.
    // shortcut: the loader names one relaxation per layer; the next shows once it is fixed.
    while let Err(e) = config::resolve(&layers) {
        let at = e
            .layer
            .and_then(|bad| layers.iter().position(|l| l.source.layer == bad));
        let Some(at) = at else { break };
        let refused = layers.remove(at);
        let key = e.key.unwrap_or_default();
        let path = shown_path(&refused.source.path.unwrap_or_default());
        let relax = |paths: &str| {
            rerun(format!(
                "edit {key} in {paths} so that it only tightens the bounding layer"
            ))
        };
        let remedy = relax(&path);
        let id = refused.source.layer.as_str();
        if let Some(item) = items.iter_mut().find(|item| item.id == id) {
            item.status = Status::Incompatible;
            item.detail = Some(short(&e.message));
            item.remedy = Some(remedy.clone());
        }
        let id = format!("config-relaxation:{key}");
        match fixes.iter_mut().find(|fix| fix.id == id) {
            Some(fix) => {
                fix.paths.push(path);
                fix.remedy = Some(relax(&fix.paths.join(" and ")));
            }
            None => fixes.push(design(id, path, format!("tighten `{key}`"), remedy)),
        }
    }
    (items, config::resolve(&layers).ok())
}
