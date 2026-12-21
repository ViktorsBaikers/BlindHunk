use super::StoreError;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl Location {
    pub fn from_env() -> Result<Self, StoreError> {
        Self::from_vars(|k| std::env::var_os(k))
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, StoreError> {
        if let Some(home) = get("BLINDHUNK_HOME") {
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                return Err(StoreError::Store(format!(
                    "BLINDHUNK_HOME must be an absolute path, got {home:?}; set it to an absolute directory or unset it"
                )));
            }
            return Ok(Self {
                data: home.join("data"),
                cache: home.join("cache"),
            });
        }
        let absolute = |k: &str| get(k).map(PathBuf::from).filter(|p| p.is_absolute());
        let home = absolute("HOME");
        let pick = |xdg: &str, linux_rel: &str, macos_rel: &str| {
            let rel = if cfg!(target_os = "macos") {
                macos_rel
            } else {
                linux_rel
            };
            let base = if cfg!(target_os = "macos") {
                None
            } else {
                absolute(xdg)
            };
            base.or_else(|| home.as_ref().map(|h| h.join(rel)))
                .map(|p| p.join("blindhunk"))
                .ok_or_else(|| {
                    StoreError::Store(
                        "cannot locate the store: set BLINDHUNK_HOME to an absolute directory"
                            .into(),
                    )
                })
        };
        Ok(Self {
            data: pick(
                "XDG_DATA_HOME",
                ".local/share",
                "Library/Application Support",
            )?,
            cache: pick("XDG_CACHE_HOME", ".cache", "Library/Caches")?,
        })
    }
}
