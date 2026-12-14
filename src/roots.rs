//! Library-root identity and filesystem capability contracts.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::Library;
use crate::{Error, Result};

/// Stable root identity independent of its mount path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct RootId(String);

impl RootId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let id = Uuid::parse_str(&value)
            .map_err(|error| Error::Root(format!("invalid root ID: {error}")))?;
        Ok(Self(id.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for RootId {
    fn default() -> Self {
        Self::new()
    }
}

impl<'de> Deserialize<'de> for RootId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RootState {
    Online,
    Offline,
    ReadOnly,
    Degraded,
}

impl RootState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::ReadOnly => "read-only",
            Self::Degraded => "degraded",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "online" => Ok(Self::Online),
            "offline" => Ok(Self::Offline),
            "read-only" => Ok(Self::ReadOnly),
            "degraded" => Ok(Self::Degraded),
            _ => Err(Error::Root(format!("unknown root state: {value}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum CaseBehavior {
    Sensitive,
    Insensitive,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum NormalizationBehavior {
    Preserves,
    Normalizes,
    Unknown,
}

/// Observed or conservatively inferred safety properties for a root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct RootCapabilities {
    schema: u32,
    state: RootState,
    read_only: bool,
    case_behavior: CaseBehavior,
    normalization_behavior: NormalizationBehavior,
    advisory_locking: bool,
    atomic_rename: bool,
    no_replace_rename: bool,
    symlink_safe_resolution: bool,
    max_component_bytes: usize,
    observed_at: String,
}

impl RootCapabilities {
    /// Inspect the root or its nearest existing ancestor without writing to it.
    pub fn detect(root: &Path) -> Result<Self> {
        crate::fsops::validate_absolute_root_path(root)?;
        let existing = nearest_existing_ancestor(root)?;
        let metadata = std::fs::symlink_metadata(&existing)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(Error::Root(format!(
                "root ancestor is not a real directory: {}",
                existing.display()
            )));
        }
        let read_only = metadata.permissions().readonly();
        let state = if !root.exists() && root != existing {
            if read_only {
                RootState::ReadOnly
            } else {
                RootState::Online
            }
        } else if read_only {
            RootState::ReadOnly
        } else {
            RootState::Online
        };
        Ok(Self {
            schema: 1,
            state,
            read_only,
            case_behavior: platform_case_behavior(),
            normalization_behavior: platform_normalization_behavior(),
            advisory_locking: true,
            atomic_rename: platform_has_atomic_rename(),
            no_replace_rename: platform_has_noreplace(),
            symlink_safe_resolution: platform_has_safe_resolution(),
            max_component_bytes: 255,
            observed_at: crate::format_timestamp(Timestamp::now()),
        })
    }

    /// Fail closed unless all mutation guarantees are available.
    pub fn require_safe_mutation(&self) -> Result<()> {
        let safe = self.state == RootState::Online
            && !self.read_only
            && self.advisory_locking
            && self.atomic_rename
            && self.no_replace_rename
            && self.symlink_safe_resolution;
        if safe {
            Ok(())
        } else {
            Err(Error::Root(
                "root cannot provide locking, anchored resolution, atomic rename, and no-replace guarantees"
                    .into(),
            ))
        }
    }

    #[must_use]
    pub const fn state(&self) -> RootState {
        self.state
    }

    #[must_use]
    pub const fn case_behavior(&self) -> CaseBehavior {
        self.case_behavior
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryRoot {
    id: RootId,
    path: PathBuf,
    state: RootState,
    capabilities: RootCapabilities,
}

impl LibraryRoot {
    /// Require online policy and safe filesystem capabilities for file changes.
    pub fn require_safe_mutation(&self) -> Result<()> {
        if self.state != RootState::Online {
            return Err(Error::Root(
                "library root must be online for file changes".into(),
            ));
        }
        crate::fsops::validate_absolute_root_path(&self.path)?;
        self.capabilities.require_safe_mutation()
    }

    #[must_use]
    pub const fn id(&self) -> &RootId {
        &self.id
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn state(&self) -> RootState {
        self.state
    }

    #[must_use]
    pub const fn capabilities(&self) -> &RootCapabilities {
        &self.capabilities
    }
}

impl Library {
    /// Check saved root policy while preserving unregistered legacy assets.
    pub(crate) fn require_root_mutation(&self, root_id: &str) -> Result<()> {
        let id = RootId::parse(root_id)?;
        if id.as_str() == "00000000-0000-0000-0000-000000000000" {
            let state = self.conn.query_row(
                "SELECT state FROM library_roots WHERE id = ?1",
                [id.as_str()],
                |row| row.get::<_, String>(0),
            )?;
            if state == "legacy" {
                return Ok(());
            }
        }
        self.library_root(&id)?.require_safe_mutation()
    }

    /// Check the saved policy for an asset's registered root.
    pub(crate) fn require_asset_root_mutation(&self, asset_id: &str) -> Result<()> {
        let (root_id, path) = self.conn.query_row(
            "SELECT root_id, absolute_path FROM assets WHERE id = ?1",
            [asset_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        self.require_root_mutation(&root_id)?;
        self.require_path_root_mutation(Path::new(&path))
    }

    /// Check all registered ancestors for a file or directory.
    pub(crate) fn require_path_root_mutation(&self, path: &Path) -> Result<()> {
        root_path_text(path)?;
        let mut statement = self
            .conn
            .prepare_cached("SELECT id, path FROM library_roots WHERE state != 'legacy'")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let stored = PathBuf::from(row.get::<_, String>(1)?);
            crate::fsops::validate_absolute_root_path(&stored)?;
            if path.starts_with(stored) {
                self.require_root_mutation(&row.get::<_, String>(0)?)?;
            }
        }
        Ok(())
    }

    pub(crate) fn registered_root_for_path(&self, path: &Path) -> Result<Option<LibraryRoot>> {
        root_path_text(path)?;
        let mut statement = self
            .conn
            .prepare("SELECT id, path FROM library_roots WHERE state != 'legacy'")?;
        let mut rows = statement.query([])?;
        let mut found: Option<(usize, String)> = None;
        let mut ambiguous = false;
        while let Some(row) = rows.next()? {
            let stored = PathBuf::from(row.get::<_, String>(1)?);
            crate::fsops::validate_absolute_root_path(&stored)?;
            if !path.starts_with(&stored) {
                continue;
            }
            let depth = stored.components().count();
            match &found {
                Some((existing_depth, _id)) if *existing_depth > depth => {}
                Some((existing_depth, _id)) if *existing_depth == depth => ambiguous = true,
                _ => {
                    found = Some((depth, row.get(0)?));
                    ambiguous = false;
                }
            }
        }
        if ambiguous {
            return Err(Error::Root(
                "multiple roots use the same path. Review the root records".into(),
            ));
        }
        found
            .map(|(_depth, id)| self.library_root(&RootId::parse(id)?))
            .transpose()
    }

    /// Register a stable root UUID without claiming ownership of any files.
    pub fn register_root(&self, path: &Path) -> Result<LibraryRoot> {
        let path_text = root_path_text(path)?;
        if let Some(root) = self.registered_root_for_path(path)? {
            if root.path() == path {
                return Ok(root);
            }
        }
        let capabilities = RootCapabilities::detect(path)?;
        let id = RootId::new();
        let now = crate::format_timestamp(Timestamp::now());
        self.conn.execute(
            "INSERT INTO library_roots
             (id, path, state, capabilities_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![
                id.as_str(),
                path_text,
                capabilities.state().as_str(),
                serde_json::to_string(&capabilities)?,
                now
            ],
        )?;
        Ok(LibraryRoot {
            id,
            path: path.to_path_buf(),
            state: capabilities.state(),
            capabilities,
        })
    }

    pub fn library_root(&self, id: &RootId) -> Result<LibraryRoot> {
        self.conn
            .query_row(
                "SELECT path, state, capabilities_json FROM library_roots
                 WHERE id = ?1 AND state != 'legacy'",
                [id.as_str()],
                |row| {
                    Ok((
                        PathBuf::from(row.get::<_, String>(0)?),
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| Error::Root("library root does not exist".into()))
            .and_then(|(path, state, capabilities)| {
                Ok(LibraryRoot {
                    id: id.clone(),
                    path,
                    state: RootState::parse(&state)?,
                    capabilities: serde_json::from_str(&capabilities)?,
                })
            })
    }

    pub fn library_roots_page(
        &self,
        after_id: Option<&RootId>,
        limit: u32,
    ) -> Result<Vec<LibraryRoot>> {
        if limit == 0 || limit > 4096 {
            return Err(Error::Root(
                "library-root limit must be between 1 and 4096".into(),
            ));
        }
        let mut statement = self.conn.prepare(
            "SELECT id, path, state, capabilities_json FROM library_roots
             WHERE state != 'legacy' AND id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let roots = statement
            .query_map(params![after_id.map_or("", RootId::as_str), limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .map(|row| {
                let (id, path, state, capabilities) = row?;
                Ok(LibraryRoot {
                    id: RootId::parse(id)?,
                    path,
                    state: RootState::parse(&state)?,
                    capabilities: serde_json::from_str(&capabilities)?,
                })
            })
            .collect();
        roots
    }

    /// Change availability policy. Returning online always refreshes capabilities.
    pub fn set_root_state(&self, id: &RootId, state: RootState) -> Result<LibraryRoot> {
        let current = self.library_root(id)?;
        let capabilities = if state == RootState::Online {
            let detected = RootCapabilities::detect(current.path())?;
            if detected.state() != RootState::Online {
                return Err(Error::Root(
                    "root cannot be marked online because it is unavailable or read-only".into(),
                ));
            }
            detected
        } else {
            current.capabilities
        };
        let changed = self.conn.execute(
            "UPDATE library_roots
             SET state = ?2, capabilities_json = ?3, updated_at = ?4
             WHERE id = ?1 AND state != 'legacy'",
            params![
                id.as_str(),
                state.as_str(),
                serde_json::to_string(&capabilities)?,
                crate::format_timestamp(Timestamp::now())
            ],
        )?;
        if changed != 1 {
            return Err(Error::Root("library root state update was stale".into()));
        }
        Ok(LibraryRoot {
            id: id.clone(),
            path: current.path,
            state,
            capabilities,
        })
    }
}

fn root_path_text(path: &Path) -> Result<&str> {
    crate::fsops::validate_absolute_root_path(path)?;
    path.to_str()
        .ok_or_else(|| Error::Root("library root path must be valid UTF-8".into()))
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let mut current = path;
    loop {
        if current.exists() || current.is_symlink() {
            return Ok(current.to_path_buf());
        }
        current = current
            .parent()
            .ok_or_else(|| Error::Root("root has no existing ancestor".into()))?;
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const fn platform_case_behavior() -> CaseBehavior {
    CaseBehavior::Sensitive
}

#[cfg(windows)]
const fn platform_case_behavior() -> CaseBehavior {
    CaseBehavior::Insensitive
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
const fn platform_case_behavior() -> CaseBehavior {
    CaseBehavior::Unknown
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
const fn platform_normalization_behavior() -> NormalizationBehavior {
    NormalizationBehavior::Preserves
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
const fn platform_normalization_behavior() -> NormalizationBehavior {
    NormalizationBehavior::Unknown
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
const fn platform_has_atomic_rename() -> bool {
    true
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
const fn platform_has_atomic_rename() -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "android", windows))]
const fn platform_has_noreplace() -> bool {
    true
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
const fn platform_has_noreplace() -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const fn platform_has_safe_resolution() -> bool {
    true
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn platform_has_safe_resolution() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_root_id_forms_find_the_stored_root() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let library = Library::open_in_memory()?;
        let root = library.register_root(temporary.path())?;
        let uuid =
            Uuid::parse_str(root.id().as_str()).map_err(|error| Error::Root(error.to_string()))?;
        for value in [
            uuid.simple().to_string(),
            uuid.braced().to_string(),
            uuid.urn().to_string(),
            root.id().as_str().to_ascii_uppercase(),
        ] {
            let parsed = RootId::parse(&value)?;
            let found = library.library_root(&parsed);
            assert!(found.is_ok(), "{value} missed the stored root: {found:?}");
            assert_eq!(&parsed, root.id());
            assert_eq!(
                &serde_json::from_value::<RootId>(serde_json::json!(value))?,
                root.id()
            );
        }
        Ok(())
    }

    #[test]
    fn equivalent_root_spellings_reuse_identity() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("library");
        std::fs::create_dir(&path)?;
        let library = Library::open_in_memory()?;
        let root = library.register_root(&path)?;
        for alias in [
            PathBuf::from(format!("{}/", path.display())),
            temporary.path().join(".").join("library"),
        ] {
            assert_eq!(
                library.register_root(&alias)?.id(),
                root.id(),
                "equivalent path created another root: {}",
                alias.display()
            );
        }
        assert_eq!(library.library_roots_page(None, 10)?.len(), 1);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn equivalent_root_spellings_preserve_saved_policy() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("library");
        std::fs::create_dir(&path)?;
        let library = Library::open_in_memory()?;
        let root = library.register_root(&path)?;
        library.set_root_state(root.id(), RootState::Offline)?;
        for alias in [
            PathBuf::from(format!("{}/", path.display())),
            temporary.path().join(".").join("library"),
        ] {
            assert!(
                library.require_path_root_mutation(&alias).is_err(),
                "equivalent path bypassed saved root policy: {}",
                alias.display()
            );
        }
        Ok(())
    }

    #[test]
    fn root_registration_rejects_parent_components() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        std::fs::create_dir(temporary.path().join("intermediate"))?;
        std::fs::create_dir(temporary.path().join("library"))?;
        let alias = temporary.path().join("intermediate/../library");
        let library = Library::open_in_memory()?;
        assert!(
            library.register_root(&alias).is_err(),
            "root registration accepted parent components"
        );
        assert!(library.library_roots_page(None, 10)?.is_empty());
        Ok(())
    }

    #[test]
    fn root_policy_lookup_rejects_parent_components() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        std::fs::create_dir(temporary.path().join("intermediate"))?;
        std::fs::create_dir(temporary.path().join("library"))?;
        let alias = temporary.path().join("intermediate/../library");
        let library = Library::open_in_memory()?;
        let root = library.register_root(&temporary.path().join("library"))?;
        library.set_root_state(root.id(), RootState::Offline)?;
        assert!(
            library.require_path_root_mutation(&alias).is_err(),
            "parent components bypassed root policy lookup"
        );
        Ok(())
    }

    #[test]
    fn local_root_exposes_a_serializable_capability_profile() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let capabilities = RootCapabilities::detect(temporary.path())?;
        #[cfg(target_os = "linux")]
        capabilities.require_safe_mutation()?;
        let json = serde_json::to_string(&capabilities)?;
        assert!(json.contains("no_replace_rename"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_root_is_rejected() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let link = temporary.path().join("link");
        std::os::unix::fs::symlink(temporary.path(), &link)?;
        assert!(RootCapabilities::detect(&link).is_err());
        Ok(())
    }

    #[test]
    fn root_identity_survives_explicit_availability_changes() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let library = Library::open_in_memory()?;
        let registered = library.register_root(temporary.path())?;
        assert_eq!(registered.state(), RootState::Online);
        let offline = library.set_root_state(registered.id(), RootState::Offline)?;
        assert_eq!(offline.id(), registered.id());
        assert_eq!(offline.state(), RootState::Offline);
        let online = library.set_root_state(registered.id(), RootState::Online)?;
        assert_eq!(online.id(), registered.id());
        assert_eq!(online.state(), RootState::Online);
        assert_eq!(library.library_roots_page(None, 10)?.len(), 1);
        Ok(())
    }
}
