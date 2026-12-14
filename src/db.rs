//! SQLite-backed library, audit, journal, and recovery APIs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use rusqlite::types::{Type, Value};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Transaction};

use crate::artwork::ArtworkAssetMetadata;
use crate::asset::{digest_file, digest_reader};
use crate::failpoints;
use crate::fsops::AnchoredRoot;
use crate::lease::CollectionLease;
use crate::media::{decoded_audio_essence_hash, probe_media};
use crate::migrations::{self, MigrationReport};
use crate::operations::{append_plan_event, PlanId};
use crate::query::Query;
use crate::roots::RootCapabilities;
use crate::{
    validate_album_metadata, validate_item_metadata, Album, AudioFormat, Error, ExtendedMetadata,
    ExternalId, FlexibleValue, Item, Result,
};

const METADATA_BATCH_SIZE: usize = 256;

mod ownership;

#[cfg(test)]
thread_local! {
    static REGEXP_COMPILATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct Library {
    pub(crate) conn: Connection,
    path: Option<PathBuf>,
    migration_report: MigrationReport,
    lease: Option<CollectionLease>,
}

/// Validate `field=value` modifications without opening a library or changing any rows.
pub fn validate_modification_fields(fields: &[String]) -> Result<()> {
    parse_modifications(fields).map(|_modifications| ())
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Stats {
    pub tracks: u64,
    pub albums: u64,
    pub artists: u64,
    pub total_length: f64,
    pub total_size: u64,
    pub unknown_sizes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "issue", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum AuditIssue {
    DatabaseIntegrity {
        detail: String,
    },
    ForeignKeyViolations {
        count: u64,
    },
    MissingFile {
        item_id: i64,
        path: PathBuf,
    },
    UnknownFileSize {
        item_id: i64,
        path: PathBuf,
    },
    OrphanedItem {
        item_id: i64,
        album_id: i64,
    },
    SearchIndexInconsistent {
        detail: String,
    },
    InvalidTimestamp {
        table: &'static str,
        row_id: i64,
        field: &'static str,
        value: String,
    },
    MissingManagedAsset {
        asset_id: String,
        path: PathBuf,
        role: String,
    },
    MissingAssetRecord {
        item_id: i64,
        path: PathBuf,
    },
    UnverifiedAsset {
        asset_id: String,
        path: PathBuf,
    },
    AssetSizeMismatch {
        asset_id: String,
        path: PathBuf,
        expected: u64,
        actual: u64,
    },
    AssetMtimeMismatch {
        asset_id: String,
        path: PathBuf,
        expected: String,
        actual: String,
    },
    AssetEntryIdentityMismatch {
        asset_id: String,
        path: PathBuf,
    },
    AssetDigestMismatch {
        asset_id: String,
        path: PathBuf,
        algorithm: &'static str,
    },
    AssetUnreadable {
        asset_id: String,
        path: PathBuf,
        detail: String,
    },
    OrphanedManagedAsset {
        asset_id: String,
        path: PathBuf,
    },
    ProjectionDiverged {
        asset_id: String,
        path: PathBuf,
        state: String,
    },
    MediaPropertiesMismatch {
        asset_id: String,
        path: PathBuf,
    },
    AudioEssenceMismatch {
        asset_id: String,
        path: PathBuf,
    },
    RetainedFileOwnershipConflict {
        path: PathBuf,
        asset_id: String,
        operation_id: String,
    },
    IncompatibleCatalogLink {
        item_id: i64,
    },
}

/// Cost and depth of a library audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AuditMode {
    /// Compare catalog state, paths, sizes, mtimes, ownership, and projections.
    #[default]
    Quick,
    /// Also read every managed asset and compare BLAKE3 and SHA-256 fixity.
    Deep,
}

#[derive(Debug, Clone, Default)]
pub struct AuditReport {
    issues: Vec<AuditIssue>,
    omitted: u64,
}

impl AuditReport {
    /// Issues retained in this bounded report.
    #[must_use]
    pub fn issues(&self) -> &[AuditIssue] {
        &self.issues
    }

    /// Number of additional issues omitted after the report limit was reached.
    #[must_use]
    pub const fn omitted(&self) -> u64 {
        self.omitted
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.issues.is_empty() && self.omitted == 0
    }
}

const AUDIT_ISSUE_LIMIT: usize = 4_096;

#[derive(Default)]
struct AuditIssues {
    values: Vec<AuditIssue>,
    omitted: u64,
}

impl AuditIssues {
    fn push(&mut self, issue: AuditIssue) {
        if self.values.len() < AUDIT_ISSUE_LIMIT {
            self.values.push(issue);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }
}

/// Result of an explicit full `SQLite` integrity and foreign-key check.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IntegrityReport {
    messages: Vec<String>,
    truncated: bool,
}

impl IntegrityReport {
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.messages.is_empty() && !self.truncated
    }

    #[must_use]
    pub fn messages(&self) -> &[String] {
        &self.messages
    }

    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub recovered_operations: Vec<String>,
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct VerificationReport {
    pub verified: usize,
    pub skipped: Vec<(i64, PathBuf, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperationKind {
    ImportCopy,
    ImportMove,
    ImportLink,
    ImportInPlace,
    TagWrite,
    RemoveDelete,
    ManifestWrite,
    RestoreCopy,
    PurgeDelete,
    PathWrite,
    AncillaryCopy,
    ArtworkWrite,
}

impl OperationKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ImportCopy => "import-copy",
            Self::ImportMove => "import-move",
            Self::ImportLink => "import-link",
            Self::ImportInPlace => "import-in-place",
            Self::TagWrite => "tag-write",
            Self::RemoveDelete => "remove-delete",
            Self::ManifestWrite => "manifest-write",
            Self::RestoreCopy => "restore-copy",
            Self::PurgeDelete => "purge-delete",
            Self::PathWrite => "path-write",
            Self::AncillaryCopy => "ancillary-copy",
            Self::ArtworkWrite => "artwork-write",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "import-copy" => Ok(Self::ImportCopy),
            "import-move" => Ok(Self::ImportMove),
            "import-link" => Ok(Self::ImportLink),
            "import-in-place" => Ok(Self::ImportInPlace),
            "tag-write" => Ok(Self::TagWrite),
            "remove-delete" => Ok(Self::RemoveDelete),
            "manifest-write" => Ok(Self::ManifestWrite),
            "restore-copy" => Ok(Self::RestoreCopy),
            "purge-delete" => Ok(Self::PurgeDelete),
            "path-write" => Ok(Self::PathWrite),
            "ancillary-copy" => Ok(Self::AncillaryCopy),
            "artwork-write" => Ok(Self::ArtworkWrite),
            _ => Err(Error::Recovery(format!(
                "unknown journal operation kind: {value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct JournalFile {
    pub source: PathBuf,
    pub staged: PathBuf,
    pub destination: PathBuf,
    pub content_hash: Option<String>,
    pub sha256: Option<String>,
    pub source_identity: Option<String>,
    pub owned_identity: Option<String>,
    pub role: String,
    pub state: String,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredAssetIdentity {
    pub asset_id: String,
    pub path: PathBuf,
    pub role: String,
    pub byte_size: u64,
    pub blake3: String,
    pub sha256: String,
    pub entry_identity: String,
}

#[derive(Debug)]
struct PendingOperation {
    id: String,
    kind: OperationKind,
    state: String,
    plan_id: Option<String>,
    files: Vec<JournalFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RetainedJournalFile {
    pub operation_id: String,
    pub ordinal: usize,
    pub root_id: Option<String>,
    pub asset_id: Option<String>,
    pub file: JournalFile,
}

#[derive(Debug)]
struct PreparedAsset {
    id: String,
    path: PathBuf,
    role: &'static str,
    verification_state: &'static str,
    byte_size: Option<u64>,
    blake3: Option<String>,
    sha256: Option<String>,
    mtime: Option<Timestamp>,
    entry_identity: Option<String>,
    media_json: Option<String>,
    audio_essence_hash: Option<String>,
}

impl Library {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let database = database_path_for_write(path)?;
        let lease = CollectionLease::acquire_exclusive(&database)?;
        let mut conn = Connection::open(&database)?;
        configure_connection(&conn)?;
        let migration_report = migrations::run_migrations(&mut conn, Some(&database))?;
        let needs_size_backfill = migration_report.from_version < 2;
        let mut library = Self {
            conn,
            path: Some(path.to_path_buf()),
            migration_report,
            lease: Some(lease),
        };
        if needs_size_backfill {
            library.backfill_file_sizes()?;
        }
        Ok(library)
    }

    /// Open a read-only view without changing the source database.
    ///
    /// Missing and legacy databases use in-memory views. Setup finishes before writes are disabled.
    /// A current schema is opened read-only without copying the database.
    pub fn open_snapshot(path: &Path) -> Result<Self> {
        if journal_entry_exists(path)? {
            use std::io::Read as _;
            let mut header = [0; 20];
            let mut input = std::fs::File::open(path)?;
            if input.metadata()?.len() >= 20 {
                input.read_exact(&mut header)?;
                if header[18] == 2 || header[19] == 2 {
                    return Err(Error::Operation("Cannot preview a catalog in WAL mode without risking changes to its companion files. Use a consistent backup in DELETE mode.".into()));
                }
            }
            let source =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            configure_connection(&source)?;
            if migrations::current_version(&source)? == migrations::LATEST_VERSION {
                let migration_report = migrations::validate_current_schema(&source)?;
                return Ok(Self {
                    conn: source,
                    path: Some(path.to_path_buf()),
                    migration_report,
                    lease: None,
                });
            }
            let mut conn = Connection::open_in_memory()?;
            {
                let backup = rusqlite::backup::Backup::new(&source, &mut conn)?;
                backup.run_to_completion(100, Duration::from_millis(5), None)?;
            }
            configure_connection(&conn)?;
            let migration_report = migrations::run_migrations(&mut conn, None)?;
            let needs_size_backfill = migration_report.from_version < 2;
            let mut library = Self {
                conn,
                path: None,
                migration_report,
                lease: None,
            };
            if needs_size_backfill {
                library.backfill_file_sizes()?;
            }
            library.conn.pragma_update(None, "query_only", true)?;
            return Ok(library);
        }

        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        let migration_report = migrations::run_migrations(&mut conn, None)?;
        conn.pragma_update(None, "query_only", true)?;
        Ok(Self {
            conn,
            path: None,
            migration_report,
            lease: None,
        })
    }

    /// Open a current-schema catalog for ordinary reads without taking the writer lease.
    /// This never migrates, recovers, or copies the database.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure_connection(&conn)?;
        let migration_report = migrations::validate_current_schema(&conn)?;
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
            migration_report,
            lease: None,
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        let migration_report = migrations::run_migrations(&mut conn, None)?;
        Ok(Self {
            conn,
            path: None,
            migration_report,
            lease: None,
        })
    }

    #[must_use]
    pub const fn migration_report(&self) -> &MigrationReport {
        &self.migration_report
    }

    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn audit(&self) -> Result<AuditReport> {
        self.audit_with_mode(AuditMode::Quick)
    }

    pub fn audit_with_mode(&self, mode: AuditMode) -> Result<AuditReport> {
        if mode == AuditMode::Deep {
            return Err(Error::Operation(
                "deep audit must use the durable, paged fixity workflow".into(),
            ));
        }
        let mut issues = AuditIssues::default();
        self.audit_retained_ownership(&mut issues)?;
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, file_size, added, mtime FROM items ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, Option<u64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (item_id, path, file_size, added, mtime) = row?;
            if !path.exists() {
                issues.push(AuditIssue::MissingFile { item_id, path });
            } else if file_size.is_none() {
                issues.push(AuditIssue::UnknownFileSize { item_id, path });
            }
            for (field, value) in [("added", added), ("mtime", mtime)] {
                if !valid_datetime(&value) {
                    issues.push(AuditIssue::InvalidTimestamp {
                        table: "items",
                        row_id: item_id,
                        field,
                        value,
                    });
                }
            }
        }

        let mut statement = self.conn.prepare(
            "SELECT i.id, i.path FROM items i
             WHERE NOT EXISTS(
                 SELECT 1 FROM item_assets ia
                 WHERE ia.item_id = i.id AND ia.relationship = 'audio'
             ) ORDER BY i.id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
            ))
        })?;
        for row in rows {
            let (item_id, path) = row?;
            issues.push(AuditIssue::MissingAssetRecord { item_id, path });
        }

        let mut stmt = self
            .conn
            .prepare("SELECT id, added FROM albums ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (row_id, value) = row?;
            if !valid_datetime(&value) {
                issues.push(AuditIssue::InvalidTimestamp {
                    table: "albums",
                    row_id,
                    field: "added",
                    value,
                });
            }
        }

        let mut stmt = self.conn.prepare(
            "SELECT i.id, i.album_id
             FROM items i LEFT JOIN albums a ON a.id = i.album_id
             WHERE i.album_id IS NOT NULL AND a.id IS NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            let (item_id, album_id) = row?;
            issues.push(AuditIssue::OrphanedItem { item_id, album_id });
        }

        self.audit_search_index(&mut issues)?;
        let mut links=self.conn.prepare("SELECT i.id FROM items i
            LEFT JOIN albums a ON a.id=i.album_id LEFT JOIN recordings r ON r.id=i.recording_id
            LEFT JOIN release_tracks t ON t.id=i.release_track_id LEFT JOIN media m ON m.id=t.medium_id
            LEFT JOIN releases e ON e.id=a.canonical_release_id
            WHERE (i.recording_id IS NOT NULL AND r.title IS NOT i.title)
               OR (i.release_track_id IS NOT NULL AND (t.title IS NOT i.title OR t.recording_id IS NOT i.recording_id OR m.release_id IS NOT a.canonical_release_id OR m.position IS NOT COALESCE(i.disc,1)))
               OR (a.canonical_release_id IS NOT NULL AND e.title IS NOT i.album)")?;
        for id in links.query_map([], |row| row.get(0))? {
            issues.push(AuditIssue::IncompatibleCatalogLink { item_id: id? });
        }
        self.audit_assets(&mut issues)?;
        Ok(AuditReport {
            issues: issues.values,
            omitted: issues.omitted,
        })
    }

    fn audit_search_index(&self, issues: &mut AuditIssues) -> Result<()> {
        // A normal SELECT from an external-content FTS5 table reads rows from `items`, so a
        // join cannot reveal drift in the actual index. Rank 1 asks FTS5 to compare its index
        // against that content table without changing either one.
        let mut copy;
        let check = if self.conn.is_readonly(rusqlite::MAIN_DB)?
            || self
                .conn
                .pragma_query_value(None, "query_only", |row| row.get::<_, bool>(0))?
        {
            copy = Connection::open_in_memory()?;
            rusqlite::backup::Backup::new(&self.conn, &mut copy)?.run_to_completion(
                256,
                Duration::from_millis(5),
                None,
            )?;
            &copy
        } else {
            &self.conn
        };
        if let Err(error) = check.execute(
            "INSERT INTO items_fts(items_fts, rank) VALUES('integrity-check', 1)",
            [],
        ) {
            issues.push(AuditIssue::SearchIndexInconsistent {
                detail: error.to_string(),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn audit_assets(&self, issues: &mut AuditIssues) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT a.id, a.absolute_path, a.role, a.verification_state,
                    a.byte_size, a.mtime, a.entry_identity,
                    a.projection_state, a.managed, a.media_json,
                    EXISTS(SELECT 1 FROM item_assets ia WHERE ia.asset_id = a.id)
                    OR EXISTS(SELECT 1 FROM album_assets aa WHERE aa.asset_id = a.id)
                    OR EXISTS(SELECT 1 FROM asset_relationships ar
                              WHERE ar.parent_asset_id = a.id OR ar.child_asset_id = a.id)
             FROM assets a ORDER BY a.id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<u64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, bool>(10)?,
            ))
        })?;
        for row in rows {
            let (
                asset_id,
                path,
                role,
                verification_state,
                expected_size,
                expected_mtime,
                expected_entry_identity,
                projection_state,
                managed,
                expected_media,
                has_owner,
            ) = row?;
            if !managed {
                if has_owner && verification_state == "unverified" {
                    issues.push(AuditIssue::UnverifiedAsset { asset_id, path });
                }
                continue;
            }
            if !has_owner {
                issues.push(AuditIssue::OrphanedManagedAsset {
                    asset_id: asset_id.clone(),
                    path: path.clone(),
                });
            }
            if projection_state != "current" {
                issues.push(AuditIssue::ProjectionDiverged {
                    asset_id: asset_id.clone(),
                    path: path.clone(),
                    state: projection_state,
                });
            }
            if !path.exists() {
                issues.push(AuditIssue::MissingManagedAsset {
                    asset_id,
                    path,
                    role,
                });
                continue;
            }
            if verification_state != "verified" {
                issues.push(AuditIssue::UnverifiedAsset {
                    asset_id: asset_id.clone(),
                    path: path.clone(),
                });
            }
            let entry_metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    issues.push(AuditIssue::AssetUnreadable {
                        asset_id,
                        path,
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            let content_metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    issues.push(AuditIssue::AssetUnreadable {
                        asset_id,
                        path,
                        detail: error.to_string(),
                    });
                    continue;
                }
            };
            if expected_entry_identity
                .as_deref()
                .is_some_and(|expected| expected != file_identity(&entry_metadata))
            {
                issues.push(AuditIssue::AssetEntryIdentityMismatch {
                    asset_id: asset_id.clone(),
                    path: path.clone(),
                });
            }
            if let Some(expected) =
                expected_size.filter(|expected| *expected != content_metadata.len())
            {
                issues.push(AuditIssue::AssetSizeMismatch {
                    asset_id: asset_id.clone(),
                    path: path.clone(),
                    expected,
                    actual: content_metadata.len(),
                });
            }
            if let Some(expected) = expected_mtime {
                let actual = crate::format_timestamp(crate::timestamp::file_timestamp(
                    entry_metadata.modified()?,
                )?);
                if actual != expected {
                    issues.push(AuditIssue::AssetMtimeMismatch {
                        asset_id: asset_id.clone(),
                        path: path.clone(),
                        expected,
                        actual,
                    });
                }
            }
            if let Some(expected) = expected_media {
                match probe_media(&path)
                    .and_then(|media| serde_json::to_string(&media).map_err(Into::into))
                {
                    Ok(actual) if actual != expected => {
                        issues.push(AuditIssue::MediaPropertiesMismatch { asset_id, path });
                    }
                    Err(error) => issues.push(AuditIssue::AssetUnreadable {
                        asset_id,
                        path,
                        detail: error.to_string(),
                    }),
                    Ok(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Run `SQLite`'s full integrity check and foreign-key validation explicitly.
    /// Ordinary opens deliberately do not pay this cost.
    pub fn integrity_check(&self) -> Result<IntegrityReport> {
        const LIMIT: usize = 100;
        let mut messages = Vec::new();
        let mut truncated = false;
        let mut statement = self.conn.prepare("PRAGMA integrity_check(100)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let message = row?;
            if message != "ok" {
                if messages.len() < LIMIT {
                    messages.push(message);
                } else {
                    truncated = true;
                }
            }
        }

        let mut statement = self.conn.prepare("PRAGMA foreign_key_check")?;
        let rows = statement.query_map([], |row| {
            Ok(format!(
                "foreign key violation: table={}, rowid={}, parent={}, constraint={}",
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?
                    .map_or_else(|| "unknown".into(), |value| value.to_string()),
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?
            ))
        })?;
        for row in rows {
            if messages.len() < LIMIT {
                messages.push(row?);
            } else {
                let _discarded = row?;
                truncated = true;
            }
        }
        Ok(IntegrityReport {
            messages,
            truncated,
        })
    }

    fn check_move_cleanup(&self, operation: &PendingOperation) -> Result<()> {
        if operation.kind == OperationKind::ImportMove
            && matches!(operation.state.as_str(), "db-committed" | "cleanup-pending")
        {
            for file in operation.files.iter().filter(|f| f.role == "track") {
                self.require_path_root_mutation(&file.source)?;
                if self.is_managed_source(&file.source)? {
                    return Err(Error::Recovery(
                        "The move source has an active owner.".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Reconcile journaled filesystem operations. This method is explicit for library callers.
    pub fn recover_pending(&mut self) -> Result<RecoveryReport> {
        self.recover_interrupted_provider_jobs()?;
        let operations = self.pending_operations()?;
        let mut report = RecoveryReport::default();
        for operation in operations {
            let result = if operation.kind == OperationKind::PurgeDelete {
                self.recover_purge(&operation)
            } else {
                self.check_move_cleanup(&operation)
                    .and_then(|()| recover_operation(&operation))
            };
            match result {
                Ok(()) => {
                    self.finish_recovered_operation(&operation)?;
                    report.recovered_operations.push(operation.id);
                }
                Err(error) => {
                    let message = format!("{}: {error}", operation.id);
                    self.set_operation_state(&operation.id, &operation.state, Some(&message))?;
                    report.unresolved.push(message);
                }
            }
        }
        Ok(report)
    }

    pub fn query_items(&self, query: &Query) -> Result<Vec<Item>> {
        let compiled = query.compile();
        let mut stmt = self.conn.prepare(&compiled.sql)?;
        let mut items = stmt
            .query_map(params_from_iter(compiled.parameters.iter()), row_to_item)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        hydrate_items(&self.conn, &mut items)?;
        Ok(items)
    }

    /// Stream at most `limit` items with complete metadata in query order.
    pub fn visit_items(
        &self,
        query: &Query,
        limit: u32,
        mut visitor: impl FnMut(Item) -> Result<()>,
    ) -> Result<()> {
        if limit == 0 || limit > 100_000 {
            return Err(Error::Query(
                "list limit must be between 1 and 100000".into(),
            ));
        }
        let mut compiled = query.compile();
        compiled.sql.push_str(", id ASC LIMIT ?");
        compiled.parameters.push(Value::Integer(i64::from(limit)));
        let mut statement = self.conn.prepare(&compiled.sql)?;
        let mut rows =
            statement.query_map(params_from_iter(compiled.parameters.iter()), row_to_item)?;
        loop {
            let mut page = rows
                .by_ref()
                .take(METADATA_BATCH_SIZE)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if page.is_empty() {
                break;
            }
            hydrate_items(&self.conn, &mut page)?;
            for item in page {
                visitor(item)?;
            }
        }
        Ok(())
    }

    /// Stream albums in query order with a bounded metadata buffer.
    pub fn visit_albums(
        &self,
        query: &Query,
        limit: u32,
        mut visitor: impl FnMut(Album) -> Result<()>,
    ) -> Result<()> {
        if limit == 0 || limit > 100_000 {
            return Err(Error::Query(
                "list limit must be between 1 and 100000".into(),
            ));
        }
        let mut compiled = query.compile_albums();
        compiled.sql.push_str(", id ASC LIMIT ?");
        compiled.parameters.push(Value::Integer(i64::from(limit)));
        let mut statement = self.conn.prepare(&compiled.sql)?;
        let mut rows =
            statement.query_map(params_from_iter(compiled.parameters.iter()), row_to_album)?;
        loop {
            let mut page = rows
                .by_ref()
                .take(METADATA_BATCH_SIZE)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if page.is_empty() {
                break;
            }
            hydrate_albums(&self.conn, &mut page)?;
            for album in page {
                visitor(album)?;
            }
        }
        Ok(())
    }

    /// Collect a deliberately bounded selection for an atomic mutating command.
    ///
    /// The extra row distinguishes an exact-limit selection from a truncated
    /// one without materializing the remainder of the catalog.
    pub fn query_items_bounded(&self, query: &Query, maximum: u32) -> Result<Vec<Item>> {
        if maximum == 0 || maximum >= 10_000 {
            return Err(Error::Query(
                "bounded selection maximum must be between 1 and 9999".into(),
            ));
        }
        let mut items = self.query_items_page(query, None, maximum + 1)?;
        if items.len() > maximum as usize {
            return Err(Error::Query(format!(
                "selection exceeds the atomic command limit of {maximum} items; narrow the query"
            )));
        }
        hydrate_items(&self.conn, &mut items)?;
        Ok(items)
    }

    /// Read a compact keyset page ordered by item ID.
    ///
    /// Extended metadata is not loaded. Use [`Self::query_items`] or
    /// [`Self::query_items_bounded`] for complete metadata.
    pub fn query_items_page(
        &self,
        query: &Query,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Item>> {
        if limit == 0 || limit > 10_000 {
            return Err(Error::Query(
                "page limit must be between 1 and 10000".into(),
            ));
        }
        let mut compiled = query.compile();
        let (selection, _ordering) = compiled
            .sql
            .rsplit_once(" ORDER BY ")
            .ok_or_else(|| Error::Query("compiled query has no stable ordering".into()))?;
        let conjunction = if selection.contains(" WHERE ") {
            " AND"
        } else {
            " WHERE"
        };
        compiled.sql = format!("{selection}{conjunction} id > ? ORDER BY id ASC LIMIT ?");
        compiled
            .parameters
            .push(Value::Integer(after_id.unwrap_or(0)));
        compiled.parameters.push(Value::Integer(i64::from(limit)));
        let mut statement = self.conn.prepare(&compiled.sql)?;
        let items = statement
            .query_map(params_from_iter(compiled.parameters.iter()), row_to_item)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::from)?;
        Ok(items)
    }

    pub fn query_albums(&self, search: Option<&str>) -> Result<Vec<Album>> {
        match search {
            None => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT * FROM albums ORDER BY albumartist, year, album")?;
                let mut albums = stmt
                    .query_map([], row_to_album)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(stmt);
                hydrate_albums(&self.conn, &mut albums)?;
                Ok(albums)
            }
            Some(search) => {
                let pattern = format!("%{}%", escape_like(search));
                let mut stmt = self.conn.prepare(
                    "SELECT * FROM albums
                     WHERE album LIKE ?1 ESCAPE '!' OR albumartist LIKE ?1 ESCAPE '!'
                     ORDER BY albumartist, year, album",
                )?;
                let mut albums = stmt
                    .query_map([pattern], row_to_album)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(stmt);
                hydrate_albums(&self.conn, &mut albums)?;
                Ok(albums)
            }
        }
    }

    /// Read a stable keyset page of albums ordered by catalog identity.
    pub fn query_albums_page(
        &self,
        search: Option<&str>,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Album>> {
        if limit == 0 || limit > 10_000 {
            return Err(Error::Query(
                "page limit must be between 1 and 10000".into(),
            ));
        }
        let after_id = after_id.unwrap_or(0);
        let mut albums = if let Some(search) = search {
            let pattern = format!("%{}%", escape_like(search));
            let mut statement = self.conn.prepare(
                "SELECT * FROM albums
                 WHERE id > ?1
                   AND (album LIKE ?2 ESCAPE '!' OR albumartist LIKE ?2 ESCAPE '!')
                 ORDER BY id ASC LIMIT ?3",
            )?;
            let page = statement
                .query_map(params![after_id, pattern, limit], row_to_album)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            page
        } else {
            let mut statement = self
                .conn
                .prepare("SELECT * FROM albums WHERE id > ?1 ORDER BY id ASC LIMIT ?2")?;
            let page = statement
                .query_map(params![after_id, limit], row_to_album)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            page
        };
        hydrate_albums(&self.conn, &mut albums)?;
        Ok(albums)
    }

    /// Refresh evidence for existing managed files without adopting legacy paths.
    pub fn verify_items(
        &mut self,
        query: &Query,
        configured_root: &Path,
    ) -> Result<VerificationReport> {
        self.verify_selected(query, configured_root, false)
    }

    /// Refresh known assets. An explicit adoption decision permits verified legacy audio.
    pub fn verify_selected(
        &mut self,
        query: &Query,
        configured_root: &Path,
        adopt: bool,
    ) -> Result<VerificationReport> {
        let exclusions = self.import_exclusions()?;
        let items = self.query_items_bounded(query, 9_999)?;
        let mut prepared = Vec::new();
        let mut report = VerificationReport::default();
        for item in items {
            let Some(item_id) = item.id else {
                continue;
            };
            let prior = self.conn.query_row("SELECT a.id,a.absolute_path,a.managed,a.verification_state FROM assets a JOIN item_assets ia ON ia.asset_id=a.id WHERE ia.item_id=?1 AND ia.relationship='audio'",[item_id],|row| Ok((row.get::<_,String>(0)?,PathBuf::from(row.get::<_,String>(1)?),row.get::<_,bool>(2)?,row.get::<_,String>(3)?))).optional()?;
            let adopting = prior
                .as_ref()
                .is_none_or(|(_, _, managed, state)| !managed || state == "unverified");
            if let Some((id, path, _, _)) = &prior {
                if path != &item.path {
                    return Err(Error::Import(
                        "The item path differs from the asset path.".into(),
                    ));
                }
                self.require_asset_root_mutation(id)?;
            }
            if adopting {
                self.require_path_root_mutation(&item.path)?;
                if !adopt {
                    report.skipped.push((
                        item_id,
                        item.path,
                        "Review ownership and use verify --adopt to claim this audio.".into(),
                    ));
                    continue;
                }
                exclusions.check_import(&item.path)?;
            }
            match prepare_asset(&item.path, "audio") {
                Ok(asset)
                    if adopting
                        && asset.verification_state == "verified"
                        && (asset.media_json.is_none()
                            || item.path.is_symlink()
                            || asset.audio_essence_hash.is_none()) =>
                {
                    report.skipped.push((
                        item_id,
                        item.path,
                        "Cannot adopt this file. Verify regular, decodable audio first.".into(),
                    ));
                }
                Ok(asset) if asset.verification_state == "verified" => {
                    let root = item
                        .path
                        .starts_with(configured_root)
                        .then(|| configured_root.to_path_buf());
                    prepared.push((item_id, asset, root));
                }
                Ok(_) => report.skipped.push((
                    item_id,
                    item.path,
                    "file is missing and cannot be verified".into(),
                )),
                Err(error) => report.skipped.push((item_id, item.path, error.to_string())),
            }
        }

        let transaction = self.conn.transaction()?;
        for (item_id, asset, root) in prepared {
            let existing = transaction
                .query_row(
                    "SELECT asset_id FROM item_assets
                     WHERE item_id = ?1 AND relationship = 'audio'",
                    [item_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if let Some(asset_id) = existing {
                update_asset(&transaction, &asset_id, &asset)?;
            } else {
                let root_id = find_or_insert_root(&transaction, root.as_deref())?;
                let asset_id = insert_asset(&transaction, &root_id, root.as_deref(), &asset)?;
                transaction.execute(
                    "INSERT INTO item_assets (item_id, asset_id, relationship)
                     VALUES (?1, ?2, 'audio')",
                    params![item_id, asset_id],
                )?;
            }
            transaction.execute(
                "UPDATE items SET file_size = ?1, mtime = ?2 WHERE id = ?3",
                params![
                    asset.byte_size,
                    asset.mtime.map(crate::format_timestamp),
                    item_id,
                ],
            )?;
            report.verified += 1;
        }
        transaction.commit()?;
        Ok(report)
    }

    pub fn stats(&self) -> Result<Stats> {
        self.conn
            .query_row(
                "SELECT tracks, albums, artists, total_length, total_size, unknown_sizes
                 FROM library_statistics WHERE singleton = 1",
                [],
                |row| {
                    Ok(Stats {
                        tracks: row.get(0)?,
                        albums: row.get(1)?,
                        artists: row.get(2)?,
                        total_length: row.get(3)?,
                        total_size: row.get(4)?,
                        unknown_sizes: row.get(5)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    /// Aggregate selected rows in `SQLite` without reading media or extended metadata.
    /// Unfiltered queries use the transactionally maintained statistics.
    pub fn stats_matching(&self, query: &Query) -> Result<Stats> {
        if !query.has_filters() {
            return self.stats();
        }
        let compiled = query.compile();
        let (selection, _) = compiled
            .sql
            .rsplit_once(" ORDER BY ")
            .ok_or_else(|| Error::Query("compiled query has no stable ordering".into()))?;
        let sql = format!(
            "SELECT COUNT(*), COUNT(DISTINCT album_id), COUNT(DISTINCT artist),
                    COALESCE(SUM(length), 0.0), COALESCE(SUM(file_size), 0),
                    COALESCE(SUM(file_size IS NULL), 0)
             FROM ({selection})"
        );
        self.conn
            .query_row(&sql, params_from_iter(compiled.parameters), |row| {
                Ok(Stats {
                    tracks: row.get(0)?,
                    albums: row.get(1)?,
                    artists: row.get(2)?,
                    total_length: row.get(3)?,
                    total_size: row.get(4)?,
                    unknown_sizes: row.get(5)?,
                })
            })
            .map_err(Into::into)
    }

    /// List custom metadata fields for command discovery.
    pub fn flexible_field_names(&self, albums: bool) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT field FROM entity_metadata
             WHERE entity_type = ?1 AND field != '__core' ORDER BY field",
        )?;
        let names = statement
            .query_map([if albums { "album" } else { "item" }], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(names)
    }

    pub fn update_item(&self, id: i64, item: &Item) -> Result<()> {
        self.update_items(&[(id, item.clone())]).map(|_| ())
    }

    /// Update a set of tag snapshots in one transaction.
    pub fn update_items(&self, items: &[(i64, Item)]) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        for (id, item) in items {
            if item.id.is_some_and(|snapshot_id| snapshot_id != *id) {
                return Err(Error::Query(format!(
                    "The tag snapshot has a different ID from item {id}."
                )));
            }
            validate_item_metadata(item)?;
            validate_metadata_positions(item.track, item.disc, &item.extended)?;
        }
        let ids = items.iter().map(|(id, _item)| *id).collect::<Vec<_>>();
        if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
            return Err(Error::Query("item IDs must not be repeated".into()));
        }
        let transaction = self.conn.unchecked_transaction()?;
        for (id, item) in items {
            let (track_identity_changed, release_identity_changed,artist_changed,album_artist_changed): (bool, bool,bool,bool) = transaction
                .query_row(
                    "SELECT
                        NOT (title IS ?1 AND artist IS ?2 AND track IS ?6 AND disc IS ?7),
                        NOT (album IS ?3
                             AND COALESCE(albumartist, artist) IS COALESCE(?4, ?2)
                             AND year IS ?5), artist IS NOT ?2, COALESCE(albumartist,artist) IS NOT COALESCE(?4,?2)
                     FROM items WHERE id = ?8 AND path = ?9",
                    params![
                        item.title,
                        item.artist,
                        item.album,
                        item.albumartist,
                        item.year,
                        item.track,
                        item.disc,
                        id,
                        path_to_storage(&item.path)?,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?,row.get(2)?,row.get(3)?)),
                )
                .optional()?
                .ok_or_else(|| {
                    Error::Query(format!(
                        "The catalog no longer contains item {id} at the specified path."
                    ))
                })?;
            if transaction.execute(
                "UPDATE items SET title=?1, artist=?2, album=?3, albumartist=?4, genre=?5,
                 year=?6, track=?7, disc=?8, format=?9, bitrate=?10, length=?11,
                 file_size=?12, mtime=?13,
                 mb_trackid=CASE WHEN ?15 THEN NULL ELSE mb_trackid END,
                 external_track_id=CASE WHEN ?15 THEN NULL ELSE external_track_id END,
                 mb_albumid=CASE WHEN ?16 THEN NULL ELSE mb_albumid END,
                 external_release_id=CASE WHEN ?16 THEN NULL ELSE external_release_id END
                 WHERE id=?14",
                params![
                    item.title,
                    item.artist,
                    item.album,
                    item.albumartist,
                    item.genre,
                    item.year,
                    item.track,
                    item.disc,
                    item.format.as_str(),
                    item.bitrate,
                    item.length,
                    item.file_size,
                    crate::format_timestamp(item.mtime),
                    id,
                    track_identity_changed,
                    release_identity_changed,
                ],
            )? != 1
            {
                return Err(Error::Query(format!(
                    "item {id} no longer exists; no items were updated"
                )));
            }
            transaction.execute(
                "UPDATE items SET metadata_provider = NULL
                 WHERE id = ?1 AND external_track_id IS NULL AND external_release_id IS NULL",
                [id],
            )?;
            invalidate_external_ids(
                &transaction,
                *id,
                track_identity_changed,
                release_identity_changed,
                artist_changed,
                album_artist_changed,
            )?;
            save_tag_metadata_snapshot(&transaction, *id, &item.extended)?;
        }
        reconcile_album_membership(&transaction, &ids)?;
        transaction.commit()?;
        Ok(items.len())
    }

    pub fn modify_item(&self, id: i64, fields: &[String]) -> Result<()> {
        self.modify_items(&[id], fields).map(|_| ())
    }

    /// Modify a complete set of items in one transaction.
    ///
    /// Every field and value is validated before any row is changed. Empty values clear the
    /// optional `albumartist`, `genre`, `year`, `track`, and `disc` fields.
    ///
    /// A field whose stored value already equals the new value stays unchanged, and so do the
    /// identifiers that depend on it. The result is the number of items that changed.
    pub fn modify_items(&self, ids: &[i64], fields: &[String]) -> Result<usize> {
        let modifications = parse_modifications(fields)?;
        if ids.is_empty() {
            return Ok(0);
        }
        if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
            return Err(Error::Query("item IDs must not be repeated".into()));
        }

        let transaction = self.conn.unchecked_transaction()?;
        let mut modified_ids = Vec::with_capacity(ids.len());
        let mut reconcile_albums = false;
        for id in ids {
            let modifications = changed_modifications(&transaction, *id, &modifications)?;
            if modifications.is_empty() {
                continue;
            }
            let assignments = modifications
                .iter()
                .map(|modification| format!("{} = ?", modification.column))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!("UPDATE items SET {assignments} WHERE id = ?");
            let invalidates_track_identity = modifications.iter().any(|modification| {
                matches!(modification.column, "title" | "artist" | "track" | "disc")
            });
            let invalidates_release_identity = modifications.iter().any(|modification| {
                matches!(modification.column, "album" | "albumartist" | "year")
            });
            let modifies_artist = modifications
                .iter()
                .any(|modification| modification.column == "artist");
            reconcile_albums |= invalidates_release_identity || modifies_artist;
            let mut values = modifications
                .iter()
                .map(|modification| modification.value.clone())
                .collect::<Vec<_>>();
            values.push(Value::Integer(*id));
            if transaction.execute(&sql, params_from_iter(values.iter()))? != 1 {
                return Err(Error::Query(format!(
                    "item {id} no longer exists; no items were modified"
                )));
            }
            if invalidates_track_identity {
                transaction.execute(
                    "UPDATE items SET mb_trackid = NULL, external_track_id = NULL WHERE id = ?1",
                    [id],
                )?;
            }
            if invalidates_release_identity {
                transaction.execute(
                    "UPDATE items SET mb_albumid = NULL, external_release_id = NULL WHERE id = ?1",
                    [id],
                )?;
            } else if modifies_artist {
                transaction.execute(
                    "UPDATE items SET mb_albumid = NULL, external_release_id = NULL
                     WHERE id = ?1 AND albumartist IS NULL",
                    [id],
                )?;
            }
            if invalidates_track_identity || invalidates_release_identity || modifies_artist {
                transaction.execute(
                    "UPDATE items SET metadata_provider = NULL
                     WHERE id = ?1 AND external_track_id IS NULL AND external_release_id IS NULL",
                    [id],
                )?;
            }
            let invalidate_release_ids = invalidates_release_identity
                || (modifies_artist
                    && transaction.query_row(
                        "SELECT albumartist IS NULL FROM items WHERE id = ?1",
                        [id],
                        |row| row.get(0),
                    )?);
            invalidate_external_ids(
                &transaction,
                *id,
                invalidates_track_identity,
                invalidate_release_ids,
                modifies_artist,
                modifications.iter().any(|m| m.column == "albumartist")
                    || (modifies_artist && invalidate_release_ids),
            )?;
            synchronize_modified_metadata(&transaction, *id, &modifications)?;
            modified_ids.push(*id);
        }
        if reconcile_albums {
            reconcile_album_membership(&transaction, &modified_ids)?;
        }
        transaction.commit()?;
        Ok(modified_ids.len())
    }

    pub(crate) fn require_persistent(&self) -> Result<()> {
        if self.lease.is_none() || self.path.is_none() {
            return Err(Error::Lease(
                "File changes require a persistent catalog with an exclusive lock.".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn require_unreserved_path(&self, path: &Path) -> Result<()> {
        if self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM assets WHERE absolute_path=?1)",
            [path_to_storage(path)?],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Import(format!(
                "An existing asset reserves {}. Choose another destination.",
                path.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn is_managed_source(&self, path: &Path) -> Result<bool> {
        let path = path_to_storage(path)?;
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE path = ?1)
                 OR EXISTS(SELECT 1 FROM assets WHERE absolute_path = ?1 AND managed = 1)",
            [path],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn item_exists(&self, path: &Path) -> Result<bool> {
        let path = path_to_storage(path)?;
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM items WHERE path = ?1)",
                [path],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// Import a validated external-library snapshot in one database transaction.
    pub fn import_migrated_groups(&mut self, groups: &[(Option<Album>, Vec<Item>)]) -> Result<()> {
        let existing: u64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))?;
        if existing != 0 {
            return Err(Error::Import(
                "Beets migration requires an empty destination library".into(),
            ));
        }
        let mut prepared_groups = Vec::with_capacity(groups.len());
        for (album, items) in groups {
            if let Some(album) = album {
                validate_album_metadata(album)?;
            }
            for item in items {
                validate_item_metadata(item)?;
            }
            let mut assets = items
                .iter()
                .map(|i| unverified_asset(&i.path, "audio"))
                .collect::<Vec<_>>();
            if let Some(path) = album.as_ref().and_then(|a| a.artpath.as_ref()) {
                assets.push(unverified_asset(path, "artwork"));
            }
            prepared_groups.push(assets);
        }

        let transaction = self.conn.transaction()?;
        let root_id = find_or_insert_root(&transaction, None)?;
        for ((album, items), prepared_assets) in groups.iter().zip(&prepared_groups) {
            let album_id = album
                .as_ref()
                .map(|album| find_or_insert_album(&transaction, album))
                .transpose()?;
            let release_id = match (album_id, album.as_ref()) {
                (Some(album_id), Some(album)) => Some(ensure_normalized_album(
                    &transaction,
                    album_id,
                    album,
                    None,
                )?),
                _ => None,
            };
            for (item, asset) in items.iter().zip(&prepared_assets[..items.len()]) {
                let item_id = insert_item(&transaction, item, album_id, item.mtime)?;
                let (release_track_id, recording_id) = if let Some(release_id) = &release_id {
                    let (release_track_id, recording_id) =
                        ensure_normalized_item(&transaction, item_id, release_id, item, None)?;
                    (Some(release_track_id), recording_id)
                } else {
                    (
                        None,
                        ensure_normalized_singleton(&transaction, item_id, item, None)?,
                    )
                };
                let asset_id = insert_asset(&transaction, &root_id, None, asset)?;
                transaction.execute(
                    "INSERT INTO item_assets (item_id, asset_id, relationship)
                     VALUES (?1, ?2, 'audio')",
                    params![item_id, asset_id],
                )?;
                transaction.execute(
                    "INSERT INTO recording_assets
                     (recording_id, release_track_id, asset_id, relationship)
                     VALUES (?1, ?2, ?3, 'audio')",
                    params![recording_id, release_track_id, asset_id],
                )?;
            }
            if let (Some(album_id), Some(artwork)) = (album_id, prepared_assets.get(items.len())) {
                let asset_id = insert_asset(&transaction, &root_id, None, artwork)?;
                transaction.execute(
                    "INSERT INTO album_assets (album_id, asset_id, relationship)
                     VALUES (?1, ?2, 'front')",
                    params![album_id, asset_id],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Check the catalog values that determine the file name and tags.
    pub(crate) fn require_current_file_plan(&self, planned: &Item, source: &Path) -> Result<i64> {
        let id = planned
            .id
            .ok_or_else(|| Error::Import("The file plan has no item ID.".into()))?;
        let mut current = self
            .conn
            .query_row("SELECT * FROM items WHERE id = ?1", [id], row_to_item)
            .optional()?
            .ok_or_else(|| Error::Import(format!("The catalog no longer contains item {id}.")))?;
        current.extended = load_extended_metadata(&self.conn, "item", id)?;
        if current.path != source
            || CORE_FIELDS
                .into_iter()
                .any(|field| core_field_value(&current, field) != core_field_value(planned, field))
            || current.extended != planned.extended
            || current.track_external_id != planned.track_external_id
            || current.release_external_id != planned.release_external_id
        {
            return Err(Error::Import(format!(
                "Catalog data changed for item {id}. Review the new catalog values."
            )));
        }
        Ok(id)
    }

    pub(crate) fn verified_asset_for_item(
        &self,
        item_id: i64,
        expected_path: &Path,
    ) -> Result<StoredAssetIdentity> {
        let asset = self
            .conn
            .query_row(
                "SELECT a.id, a.absolute_path, a.role, a.byte_size, a.blake3, a.sha256,
                        a.entry_identity, a.verification_state, a.managed
                 FROM assets a
                 JOIN item_assets ia ON ia.asset_id = a.id
                 WHERE ia.item_id = ?1 AND ia.relationship = 'audio'",
                [item_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<u64>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, bool>(8)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                Error::Import(format!(
                    "item {item_id} has no persistent audio asset; verify it before deletion"
                ))
            })?;
        let (asset_id, path, role, byte_size, blake3, sha256, entry_identity, state, managed) =
            asset;
        if path != expected_path {
            return Err(Error::Import(format!(
                "item {item_id} path does not match its persistent asset; preserving both"
            )));
        }
        if !managed || state != "verified" {
            return Err(Error::Import(format!(
                "asset {asset_id} is {state} and cannot be deleted until verified"
            )));
        }
        Ok(StoredAssetIdentity {
            asset_id,
            path,
            role,
            byte_size: byte_size
                .ok_or_else(|| Error::Import("verified asset has no stored byte size".into()))?,
            blake3: blake3
                .ok_or_else(|| Error::Import("verified asset has no BLAKE3 digest".into()))?,
            sha256: sha256
                .ok_or_else(|| Error::Import("verified asset has no SHA-256 digest".into()))?,
            entry_identity: entry_identity.ok_or_else(|| {
                Error::Import("verified asset has no stored filesystem identity".into())
            })?,
        })
    }

    pub(crate) fn album_item_count(&self, album_id: i64) -> Result<usize> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM items WHERE album_id = ?1",
                [album_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// Adopt a specific legacy album picture after checking its owner and media.
    pub fn adopt_album_artwork(&mut self, album_id: i64, path: &Path) -> Result<()> {
        let id:String=self.conn.query_row("SELECT a.id FROM assets a JOIN album_assets aa ON a.id=aa.asset_id
            WHERE a.absolute_path=?1 AND aa.album_id=?2 AND a.role='artwork' AND a.verification_state='unverified'
            AND (SELECT count(*) FROM album_assets WHERE asset_id=a.id)=1",params![path_to_storage(path)?,album_id],|row|row.get(0))?;
        self.require_asset_root_mutation(&id)?;
        self.import_exclusions()?.check_import(path)?;
        let root = AnchoredRoot::open(
            path.parent()
                .ok_or_else(|| Error::Artwork("Missing artwork directory.".into()))?,
        )?;
        let bytes = crate::artwork::read_artwork(&root, path)?;
        let image = crate::artwork::validate_artwork(&bytes)?;
        let asset = prepare_asset(path, "artwork")?;
        if asset.sha256.as_deref() != Some(image.sha256()) || !root.entry_metadata(path)?.is_file()
        {
            return Err(Error::Artwork("The artwork changed.".into()));
        }
        let transaction = self.conn.transaction()?;
        update_asset(&transaction, &id, &asset)?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn verified_assets_for_album(
        &self,
        album_id: i64,
    ) -> Result<Vec<StoredAssetIdentity>> {
        let mut statement = self.conn.prepare(
            "SELECT a.id, a.absolute_path, a.role, a.byte_size, a.blake3,
                    a.sha256, a.entry_identity, a.verification_state, a.managed
             FROM assets a
             JOIN album_assets aa ON aa.asset_id = a.id
             WHERE aa.album_id = ?1 AND a.role = 'artwork' ORDER BY a.id",
        )?;
        let rows = statement.query_map([album_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
                row.get::<_, Option<u64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, bool>(8)?,
            ))
        })?;
        let mut assets = Vec::new();
        for row in rows {
            let (asset_id, path, role, byte_size, blake3, sha256, entry_identity, state, managed) =
                row?;
            if !managed || state != "verified" {
                return Err(Error::Import(format!(
                    "album asset {asset_id} is {state} and cannot be removed until verified"
                )));
            }
            assets.push(StoredAssetIdentity {
                asset_id,
                path,
                role,
                byte_size: byte_size.ok_or_else(|| {
                    Error::Import("verified album asset has no stored byte size".into())
                })?,
                blake3: blake3.ok_or_else(|| {
                    Error::Import("verified album asset has no BLAKE3 digest".into())
                })?,
                sha256: sha256.ok_or_else(|| {
                    Error::Import("verified album asset has no SHA-256 digest".into())
                })?,
                entry_identity: entry_identity.ok_or_else(|| {
                    Error::Import("verified album asset has no filesystem identity".into())
                })?,
            });
        }
        Ok(assets)
    }

    pub(crate) fn retained_removals_before(
        &self,
        completed_before: Timestamp,
    ) -> Result<Vec<RetainedJournalFile>> {
        self.retained_selection(completed_before, None)
    }

    pub(crate) fn retained_selection(
        &self,
        completed_before: Timestamp,
        current_purge: Option<&str>,
    ) -> Result<Vec<RetainedJournalFile>> {
        const MAXIMUM: usize = 9_999;
        let mut statement = self.conn.prepare(
            "SELECT oj.id, of.ordinal, of.source_path, of.staged_path,
                    of.destination_path, of.content_hash, of.sha256, of.source_identity,
                    of.owned_identity, of.role, of.state, of.root_id, of.asset_id
             FROM operation_journal oj
             JOIN operation_files of ON of.operation_id = oj.id
             WHERE oj.state = 'complete' AND of.state = 'quarantined'
               AND (
                   oj.kind = 'remove-delete'
                   OR (oj.kind = 'tag-write' AND of.role = 'tag-original')
               )
               AND of.staged_path NOT IN (
                   SELECT purge_file.source_path FROM operation_journal purge
                   JOIN operation_files purge_file ON purge_file.operation_id = purge.id
                   WHERE purge.kind = 'purge-delete'
                     AND purge.state != 'complete'
                     AND purge.id IS NOT ?3
               )
               AND oj.completed_at <= ?1
             ORDER BY oj.completed_at, oj.id, of.ordinal LIMIT ?2",
        )?;
        let files = statement
            .query_map(
                params![
                    crate::format_timestamp(completed_before),
                    MAXIMUM + 1,
                    current_purge
                ],
                |row| {
                    Ok(RetainedJournalFile {
                        operation_id: row.get(0)?,
                        ordinal: row.get(1)?,
                        root_id: row.get(11)?,
                        asset_id: row.get(12)?,
                        file: JournalFile {
                            source: PathBuf::from(row.get::<_, String>(2)?),
                            staged: PathBuf::from(row.get::<_, String>(3)?),
                            destination: PathBuf::from(row.get::<_, String>(4)?),
                            content_hash: row.get(5)?,
                            sha256: row.get(6)?,
                            source_identity: row.get(7)?,
                            owned_identity: row.get(8)?,
                            role: row.get(9)?,
                            state: row.get(10)?,
                        },
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if files.len() > MAXIMUM {
            return Err(Error::Query(format!(
                "purge selection exceeds the atomic command limit of {MAXIMUM} files"
            )));
        }
        Ok(files)
    }

    pub(crate) fn require_retained_root_mutation(&self, entry: &RetainedJournalFile) -> Result<()> {
        self.require_path_root_mutation(&entry.file.staged)?;
        let (root_id, asset_id, kind, plan_id, decision) = self.conn.query_row(
            "SELECT of.root_id, of.asset_id, oj.kind, oj.plan_id, oj.decision_json
             FROM operation_files of JOIN operation_journal oj ON oj.id = of.operation_id
             WHERE of.operation_id = ?1 AND of.ordinal = ?2",
            params![entry.operation_id, entry.ordinal],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )?;
        if let Some(root_id) = root_id {
            return self.require_root_mutation(&root_id);
        }
        if let Some(asset_id) = asset_id {
            let (root_id, source) = self.conn.query_row(
                "SELECT root_id, absolute_path FROM assets WHERE id = ?1",
                [&asset_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            if root_id == "00000000-0000-0000-0000-000000000000"
                || Path::new(&source) == entry.file.source
            {
                return self.require_root_mutation(&root_id);
            }
            return Err(unknown_retained_root(&entry.file));
        }
        if kind == "tag-write" && entry.file.role == "tag-original" {
            if let (Some(plan_id), Some(decision)) = (plan_id, decision) {
                let decision: serde_json::Value = serde_json::from_str(&decision)?;
                if let Some(asset_id) = decision.get("asset_id").and_then(serde_json::Value::as_str)
                {
                    let root_id = self
                        .conn
                        .query_row(
                            "SELECT a.root_id FROM assets a
                         JOIN asset_projection_steps step ON step.asset_id = a.id
                         JOIN durable_plans reviewed ON reviewed.id = step.plan_id
                         JOIN operation_files rewrite ON rewrite.operation_id = ?4
                           AND rewrite.role = 'tag-rewrite'
                         WHERE a.id = ?1 AND step.plan_id = ?2 AND a.absolute_path = ?3
                           AND reviewed.kind = 'tag-projection' AND step.state = 'published'
                           AND json_extract(reviewed.preview_json, '$.asset_id') = a.id
                           AND json_extract(reviewed.preview_json, '$.path') = ?3
                           AND rewrite.source_path = ?3 AND rewrite.destination_path = ?3
                           AND rewrite.source_identity = ?5
                           AND json_extract(step.evidence_json, '$.retained_original') = 1
                           AND json_extract(step.evidence_json, '$.entry_identity') = rewrite.owned_identity
                           AND json_extract(step.evidence_json, '$.blake3') = rewrite.content_hash
                           AND json_extract(step.evidence_json, '$.sha256') = rewrite.sha256",
                            params![
                                asset_id,
                                plan_id,
                                path_to_storage(&entry.file.source)?,
                                entry.operation_id,
                                entry.file.source_identity
                            ],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?;
                    if let Some(root_id) = root_id {
                        return self.require_root_mutation(&root_id);
                    }
                }
            }
        }
        self.require_older_retained_root_mutation(&entry.file)
    }

    fn require_older_retained_root_mutation(&self, file: &JournalFile) -> Result<()> {
        let asset = self.conn.query_row(
            "SELECT root_id, entry_identity, blake3, sha256 FROM assets WHERE absolute_path = ?1",
            [path_to_storage(&file.source)?],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?)),
        ).optional()?;
        if let Some((root_id, identity, blake3, sha256)) = asset {
            if root_id == "00000000-0000-0000-0000-000000000000"
                || (identity.is_some()
                    && identity == file.source_identity
                    && blake3.is_some()
                    && blake3 == file.content_hash
                    && file
                        .sha256
                        .as_ref()
                        .is_none_or(|hash| Some(hash) == sha256.as_ref()))
            {
                return self.require_root_mutation(&root_id);
            }
            return Err(unknown_retained_root(file));
        }
        let mut roots = self
            .conn
            .prepare("SELECT path FROM library_roots WHERE state != 'legacy'")?;
        let paths = roots.query_map([], |row| row.get::<_, String>(0))?;
        for path in paths {
            if file.source.starts_with(path?) {
                return Err(unknown_retained_root(file));
            }
        }
        Ok(())
    }

    pub(crate) fn create_operation(
        &self,
        kind: OperationKind,
        files: &[JournalFile],
    ) -> Result<String> {
        self.create_operation_for_plan(kind, files, None, None)
    }

    pub(crate) fn create_operation_for_plan(
        &self,
        kind: OperationKind,
        files: &[JournalFile],
        plan_id: Option<&str>,
        decision: Option<&serde_json::Value>,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = crate::format_timestamp(Timestamp::now());
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO operation_journal
             (id, kind, state, plan_id, decision_json, created_at, updated_at)
             VALUES (?1, ?2, 'prepared', ?3, ?4, ?5, ?5)",
            params![
                id,
                kind.as_str(),
                plan_id,
                decision.map(serde_json::to_string).transpose()?,
                now
            ],
        )?;
        for (ordinal, file) in files.iter().enumerate() {
            let source = path_to_storage(&file.source)?;
            let staged = path_to_storage(&file.staged)?;
            let destination = path_to_storage(&file.destination)?;
            transaction.execute(
                "INSERT INTO operation_files
                 (operation_id, ordinal, source_path, staged_path, destination_path,
                  content_hash, sha256, source_identity, owned_identity, role, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'prepared')",
                params![
                    id,
                    ordinal,
                    source,
                    staged,
                    destination,
                    file.content_hash,
                    file.sha256,
                    file.source_identity,
                    file.owned_identity,
                    file.role,
                ],
            )?;
        }
        transaction.commit()?;
        failpoints::hit("db.create-operation-commit")?;
        Ok(id)
    }

    /// Add one bounded unit of work to an existing typed operation.
    pub(crate) fn append_operation_file(&self, id: &str, file: &JournalFile) -> Result<usize> {
        let transaction = self.conn.unchecked_transaction()?;
        let ordinal = transaction.query_row(
            "SELECT COALESCE(MAX(ordinal) + 1, 0) FROM operation_files WHERE operation_id = ?1",
            [id],
            |row| row.get::<_, usize>(0),
        )?;
        transaction.execute(
            "INSERT INTO operation_files
             (operation_id, ordinal, source_path, staged_path, destination_path,
              content_hash, sha256, source_identity, owned_identity, role, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'prepared')",
            params![
                id,
                ordinal,
                path_to_storage(&file.source)?,
                path_to_storage(&file.staged)?,
                path_to_storage(&file.destination)?,
                file.content_hash,
                file.sha256,
                file.source_identity,
                file.owned_identity,
                file.role,
            ],
        )?;
        transaction.commit()?;
        failpoints::hit("db.append-operation-file")?;
        Ok(ordinal)
    }

    pub(crate) fn set_operation_state(
        &self,
        id: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_journal
             SET state = ?1, updated_at = ?2, error = ?3 WHERE id = ?4",
            params![state, crate::format_timestamp(Timestamp::now()), error, id],
        )?;
        require_journal_row(changed, "operation state")?;
        failpoints::hit("db.operation-state")
    }

    pub(crate) fn record_operation_failure(&self, id: &str, error: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_journal
             SET state = CASE
                   WHEN state IN ('db-committed', 'cleanup-pending', 'complete') THEN state
                   ELSE 'failed'
                 END,
                 error = ?2, updated_at = ?3
             WHERE id = ?1",
            params![id, error, crate::format_timestamp(Timestamp::now())],
        )?;
        require_journal_row(changed, "operation failure")?;
        failpoints::hit("db.operation-failure")
    }

    pub(crate) fn set_file_state(&self, id: &str, ordinal: usize, state: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_files SET state = ?1
             WHERE operation_id = ?2 AND ordinal = ?3",
            params![state, id, ordinal],
        )?;
        require_journal_row(changed, "operation file state")?;
        failpoints::hit("db.operation-file-state")
    }

    pub(crate) fn bind_operation_asset(
        &self,
        operation_id: &str,
        ordinal: usize,
        asset_id: &str,
        asset_blake3: &str,
        asset_sha256: &str,
    ) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_files
             SET asset_id = ?3, root_id = (SELECT root_id FROM assets WHERE id = ?3)
             WHERE operation_id = ?1 AND ordinal = ?2
               AND EXISTS (
                   SELECT 1 FROM assets a
                   WHERE a.id = ?3 AND a.absolute_path = operation_files.source_path
                     AND a.entry_identity = operation_files.source_identity
                     AND a.blake3 = ?4 AND a.sha256 = ?5
                     AND ((operation_files.role = 'symlink' AND operation_files.sha256 IS NULL)
                         OR (a.blake3 = operation_files.content_hash
                             AND a.sha256 = operation_files.sha256))
               )",
            params![operation_id, ordinal, asset_id, asset_blake3, asset_sha256],
        )?;
        require_journal_row(changed, "operation file asset binding")?;
        failpoints::hit("db.operation-file-asset")
    }

    pub(crate) fn set_staged_file_identity(
        &self,
        id: &str,
        ordinal: usize,
        identity: &str,
    ) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_files SET state = 'staged', owned_identity = ?1
             WHERE operation_id = ?2 AND ordinal = ?3",
            params![identity, id, ordinal],
        )?;
        require_journal_row(changed, "staged file identity")?;
        failpoints::hit("db.staged-file-identity")
    }

    pub(crate) fn set_acquired_file_identity(
        &self,
        id: &str,
        ordinal: usize,
        identity: &str,
    ) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_files SET state = 'acquired', owned_identity = ?1
             WHERE operation_id = ?2 AND ordinal = ?3 AND state = 'prepared'",
            params![identity, id, ordinal],
        )?;
        require_journal_row(changed, "acquired file identity")?;
        failpoints::hit("db.acquired-file-identity")
    }

    pub(crate) fn set_staged_file_full_evidence(
        &self,
        id: &str,
        ordinal: usize,
        identity: &str,
        blake3: &str,
        sha256: &str,
    ) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE operation_files
             SET state = 'staged', owned_identity = ?1, content_hash = ?2, sha256 = ?3
             WHERE operation_id = ?4 AND ordinal = ?5",
            params![identity, blake3, sha256, id, ordinal],
        )?;
        require_journal_row(changed, "staged file full evidence")?;
        failpoints::hit("db.staged-file-full-evidence")
    }

    #[cfg(test)]
    pub(crate) fn commit_import(
        &mut self,
        operation_id: &str,
        album: Option<&Album>,
        items: &[Item],
    ) -> Result<Option<i64>> {
        self.commit_import_at_root_with_artwork(operation_id, album, items, None, None)
    }

    #[cfg(test)]
    pub(crate) fn commit_import_at_root_with_artwork(
        &mut self,
        operation_id: &str,
        album: Option<&Album>,
        items: &[Item],
        library_root: Option<&Path>,
        original_artwork: Option<&ArtworkAssetMetadata>,
    ) -> Result<Option<i64>> {
        self.commit_selected_import(
            operation_id,
            album,
            items,
            library_root,
            original_artwork,
            None,
        )
    }

    #[allow(clippy::too_many_lines)] // One transaction commits ownership, provenance, and the journal.
    pub(crate) fn commit_selected_import(
        &mut self,
        operation_id: &str,
        album: Option<&Album>,
        items: &[Item],
        library_root: Option<&Path>,
        original_artwork: Option<&ArtworkAssetMetadata>,
        selection: Option<&crate::import::ProviderSelection>,
    ) -> Result<Option<i64>> {
        let prepared_assets = prepare_import_assets(album, items)?;
        let prepared_original = original_artwork
            .map(|metadata| prepare_asset(metadata.path(), "artwork-original"))
            .transpose()?;
        require_published_assets(
            &self.conn,
            operation_id,
            prepared_assets.iter().chain(&prepared_original),
        )?;
        let transaction = self.conn.transaction()?;
        let evidence = selection
            .map(|selected| record_selection(&transaction, selected))
            .transpose()?;
        let root_id = find_or_insert_root(&transaction, library_root)?;
        let album_id = album
            .map(|album| find_or_insert_album(&transaction, album))
            .transpose()?;
        let release_id = match (album_id, album) {
            (Some(album_id), Some(album)) => Some(ensure_normalized_album(
                &transaction,
                album_id,
                album,
                evidence.as_ref(),
            )?),
            _ => None,
        };
        for (item, asset) in items.iter().zip(&prepared_assets[..items.len()]) {
            let mtime = asset.mtime.unwrap_or(item.mtime);
            let item_id = insert_item(&transaction, item, album_id, mtime)?;
            let (release_track_id, recording_id) = if let Some(release_id) = &release_id {
                let (release_track_id, recording_id) = ensure_normalized_item(
                    &transaction,
                    item_id,
                    release_id,
                    item,
                    evidence.as_ref(),
                )?;
                (Some(release_track_id), recording_id)
            } else {
                (
                    None,
                    ensure_normalized_singleton(&transaction, item_id, item, evidence.as_ref())?,
                )
            };
            let asset_id = insert_asset(&transaction, &root_id, library_root, asset)?;
            transaction.execute(
                "INSERT INTO item_assets (item_id, asset_id, relationship)
                 VALUES (?1, ?2, 'audio')",
                params![item_id, asset_id],
            )?;
            transaction.execute(
                "INSERT INTO recording_assets
                 (recording_id, release_track_id, asset_id, relationship)
                 VALUES (?1, ?2, ?3, 'audio')",
                params![recording_id, release_track_id, asset_id],
            )?;
        }
        let projection_asset_id =
            if let (Some(album_id), Some(artwork)) = (album_id, prepared_assets.get(items.len())) {
                let asset_id = insert_asset(&transaction, &root_id, library_root, artwork)?;
                transaction.execute(
                    "INSERT INTO album_assets (album_id, asset_id, relationship)
                 VALUES (?1, ?2, 'front')",
                    params![album_id, asset_id],
                )?;
                Some(asset_id)
            } else {
                None
            };
        if let (Some(metadata), Some(original), Some(album_id), Some(release_id)) = (
            original_artwork,
            prepared_original.as_ref(),
            album_id,
            release_id.as_deref(),
        ) {
            let original_asset_id =
                find_or_reuse_asset(&transaction, &root_id, library_root, original)?;
            let relationship = format!("original-{}", metadata.provenance().role.as_str());
            transaction.execute(
                "INSERT OR IGNORE INTO album_assets (album_id, asset_id, relationship)
                 VALUES (?1, ?2, ?3)",
                params![album_id, original_asset_id, relationship],
            )?;
            store_artwork_metadata(
                &transaction,
                &original_asset_id,
                &original_asset_id,
                release_id,
                metadata,
            )?;
            if let Some(projection_asset_id) = projection_asset_id.as_deref() {
                store_artwork_metadata(
                    &transaction,
                    projection_asset_id,
                    &original_asset_id,
                    release_id,
                    metadata,
                )?;
            }
        }
        let changed = transaction.execute(
            "UPDATE operation_journal SET state = 'db-committed', updated_at = ?1
             WHERE id = ?2",
            params![crate::format_timestamp(Timestamp::now()), operation_id],
        )?;
        require_journal_row(changed, "import commit")?;
        transaction.commit()?;
        failpoints::hit("db.import-commit")?;
        Ok(album_id)
    }

    pub(crate) fn commit_removal(
        &mut self,
        operation_id: Option<&str>,
        items: &[(i64, &Path)],
    ) -> Result<()> {
        let transaction = self.conn.transaction()?;
        for (id, path) in items {
            let stored_path = path_to_storage(path)?;
            transaction.execute(
                "UPDATE assets
                 SET managed = 0,
                     verification_state = CASE WHEN ?1 IS NULL THEN verification_state ELSE 'missing' END,
                     last_verified_at = ?2
                 WHERE id IN (SELECT asset_id FROM item_assets WHERE item_id = ?3)",
                params![operation_id, crate::format_timestamp(Timestamp::now()), id],
            )?;
            if transaction.execute(
                "DELETE FROM items WHERE id = ?1 AND path = ?2",
                params![id, stored_path],
            )? != 1
            {
                return Err(Error::Import(format!(
                    "removal plan is stale for {}; no rows were removed",
                    path.display()
                )));
            }
        }
        transaction.execute(
            "UPDATE assets
             SET managed = 0,
                 verification_state = CASE WHEN ?1 IS NULL THEN verification_state ELSE 'missing' END,
                 last_verified_at = ?2
             WHERE id IN (
                 SELECT aa.asset_id FROM album_assets aa
                 WHERE NOT EXISTS (
                     SELECT 1 FROM items i WHERE i.album_id = aa.album_id
                 )
             )",
            params![operation_id, crate::format_timestamp(Timestamp::now())],
        )?;
        transaction.execute(
            "DELETE FROM albums WHERE NOT EXISTS(
                SELECT 1 FROM items WHERE items.album_id = albums.id
            )",
            [],
        )?;
        cleanup_orphan_metadata(&transaction)?;
        if let Some(operation_id) = operation_id {
            let changed = transaction.execute(
                "UPDATE operation_journal SET state = 'db-committed', updated_at = ?1
                 WHERE id = ?2",
                params![crate::format_timestamp(Timestamp::now()), operation_id],
            )?;
            require_journal_row(changed, "removal commit")?;
        }
        transaction.commit()?;
        failpoints::hit("db.removal-commit")?;
        Ok(())
    }

    pub(crate) fn commit_path_move(
        &mut self,
        operation_id: &str,
        item_id: i64,
        source: &Path,
        destination: &Path,
        library_root: &Path,
    ) -> Result<()> {
        let source = path_to_storage(source)?.to_owned();
        let destination_storage = path_to_storage(destination)?.to_owned();
        let prepared = prepare_asset(destination, "audio")?;
        require_published_assets(&self.conn, operation_id, std::iter::once(&prepared))?;
        let transaction = self.conn.transaction()?;
        let root_id = find_or_insert_root(&transaction, Some(library_root))?;
        let relative =
            path_to_storage(destination.strip_prefix(library_root).map_err(|_error| {
                Error::Import(format!(
                    "move destination escapes its library root: {}",
                    destination.display()
                ))
            })?)?;
        let changed_asset = transaction.execute(
            "UPDATE assets
             SET root_id = ?1, relative_path = ?2, absolute_path = ?3,
                 byte_size = ?4, blake3 = ?5, sha256 = ?6, mtime = ?7,
                 entry_identity = ?8, verification_state = ?9,
                 last_verified_at = ?10, managed = 1
             WHERE absolute_path = ?11
               AND id IN (SELECT asset_id FROM item_assets
                          WHERE item_id = ?12 AND relationship = 'audio')",
            params![
                root_id,
                relative,
                destination_storage,
                prepared.byte_size,
                prepared.blake3,
                prepared.sha256,
                prepared.mtime.map(crate::format_timestamp),
                prepared.entry_identity,
                prepared.verification_state,
                crate::format_timestamp(Timestamp::now()),
                source,
                item_id,
            ],
        )?;
        if changed_asset != 1 {
            return Err(Error::Import(
                "move plan is stale; its managed asset row was not updated".into(),
            ));
        }
        if transaction.execute(
            "UPDATE items SET path = ?1, mtime = ?4, file_size = ?5 WHERE id = ?2 AND path = ?3",
            params![
                destination_storage,
                item_id,
                source,
                prepared.mtime.map(crate::format_timestamp),
                prepared.byte_size
            ],
        )? != 1
        {
            return Err(Error::Import(
                "move plan is stale; no database row was updated".into(),
            ));
        }
        let changed = transaction.execute(
            "UPDATE operation_journal SET state = 'db-committed', updated_at = ?1
             WHERE id = ?2",
            params![crate::format_timestamp(Timestamp::now()), operation_id],
        )?;
        require_journal_row(changed, "move commit")?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn complete_operation(&self, id: &str) -> Result<()> {
        let now = crate::format_timestamp(Timestamp::now());
        let changed = self.conn.execute(
            "UPDATE operation_journal
             SET state = 'complete', updated_at = ?1, completed_at = ?1, error = NULL
             WHERE id = ?2 AND state != 'complete'",
            params![now, id],
        )?;
        require_journal_row(changed, "operation completion")?;
        failpoints::hit("db.operation-complete")
    }

    fn pending_operations(&self) -> Result<Vec<PendingOperation>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, state, plan_id FROM operation_journal
             WHERE state != 'complete' ORDER BY created_at, id",
        )?;
        let headers = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut operations = Vec::with_capacity(headers.len());
        for (id, kind, state, plan_id) in headers {
            let mut file_stmt = self.conn.prepare(
                "SELECT source_path, staged_path, destination_path, content_hash,
                        sha256, source_identity, owned_identity, role, state
                 FROM operation_files WHERE operation_id = ?1 ORDER BY ordinal",
            )?;
            let files = file_stmt
                .query_map([&id], |row| {
                    Ok(JournalFile {
                        source: PathBuf::from(row.get::<_, String>(0)?),
                        staged: PathBuf::from(row.get::<_, String>(1)?),
                        destination: PathBuf::from(row.get::<_, String>(2)?),
                        content_hash: row.get(3)?,
                        sha256: row.get(4)?,
                        source_identity: row.get(5)?,
                        owned_identity: row.get(6)?,
                        role: row.get(7)?,
                        state: row.get(8)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            operations.push(PendingOperation {
                id,
                kind: OperationKind::parse(&kind)?,
                state,
                plan_id,
                files,
            });
        }
        Ok(operations)
    }

    fn finish_recovered_operation(&self, operation: &PendingOperation) -> Result<()> {
        let committed = matches!(operation.state.as_str(), "db-committed" | "cleanup-pending");
        let now = crate::format_timestamp(Timestamp::now());
        let transaction = self.conn.unchecked_transaction()?;
        if !committed
            && matches!(
                operation.kind,
                OperationKind::TagWrite | OperationKind::RemoveDelete | OperationKind::ArtworkWrite
            )
        {
            transaction.execute(
                "UPDATE operation_files SET state = 'restored'
                 WHERE operation_id = ?1 AND state = 'quarantined'",
                [&operation.id],
            )?;
        }
        if operation.kind == OperationKind::PurgeDelete && committed {
            for file in &operation.files {
                transaction.execute(
                    "UPDATE operation_files SET state = 'purged'
                     WHERE staged_path = ?1 AND operation_id != ?2 AND state = 'quarantined'
                       AND operation_id IN (SELECT id FROM operation_journal WHERE state = 'complete'
                         AND (kind = 'remove-delete' OR (kind = 'tag-write' AND operation_files.role = 'tag-original')))",
                    params![path_to_storage(&file.source)?, operation.id],
                )?;
            }
        }
        if operation.kind == OperationKind::RestoreCopy {
            transaction.execute(
                "UPDATE backup_restore_runs SET state = ?2, completed_at = ?3
                 WHERE id = ?1 AND state = 'running'",
                params![
                    operation.id,
                    if committed { "complete" } else { "failed" },
                    now
                ],
            )?;
        }
        if let Some(plan_id) = &operation.plan_id {
            let plan_id = PlanId::parse(plan_id.clone())?;
            let outcome = if committed { "complete" } else { "failed" };
            let error = (!committed).then(|| {
                let kind = if operation.kind == OperationKind::PurgeDelete {
                    "purge"
                } else {
                    operation.kind.as_str()
                };
                format!("{kind} rolled back during recovery")
            });
            let changed = transaction.execute(
                "UPDATE durable_plans
                 SET state = ?2,
                     progress_current = CASE WHEN ?2 = 'complete'
                         THEN COALESCE(progress_total, progress_current) ELSE progress_current END,
                     error = ?3, updated_at = ?4, completed_at = ?4
                 WHERE id = ?1 AND state IN ('planned', 'approved', 'running', 'paused')",
                params![plan_id.as_str(), outcome, error, now],
            )?;
            if changed == 1 {
                append_plan_event(
                    &transaction,
                    &plan_id,
                    outcome,
                    &serde_json::json!({
                        "error": error,
                        "recovered_operation": operation.id,
                    }),
                )?;
            }
        }
        let changed = transaction.execute(
            "UPDATE operation_journal
             SET state = 'complete', updated_at = ?1, completed_at = ?1, error = NULL
             WHERE id = ?2 AND state != 'complete'",
            params![now, operation.id],
        )?;
        require_journal_row(changed, "recovered operation completion")?;
        transaction.commit()?;
        failpoints::hit("db.operation-complete")
    }

    fn backfill_file_sizes(&mut self) -> Result<()> {
        let rows = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, path FROM items WHERE file_size IS NULL")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let transaction = self.conn.transaction()?;
        for (id, path) in rows {
            if let Ok(metadata) = std::fs::metadata(path) {
                transaction.execute(
                    "UPDATE items SET file_size = ?1 WHERE id = ?2",
                    params![metadata.len(), id],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Modification {
    column: &'static str,
    value: Value,
}

impl Modification {
    fn current_value(&self, item: &Item) -> Value {
        core_field_value(item, self.column)
    }
}

const CORE_FIELDS: [&str; 8] = [
    "title",
    "artist",
    "album",
    "albumartist",
    "genre",
    "year",
    "track",
    "disc",
];

fn core_field_value(item: &Item, column: &str) -> Value {
    let text = |value: &str| Value::Text(value.to_owned());
    let optional_text = |value: &Option<String>| value.as_deref().map_or(Value::Null, text);
    let number = |value: Option<i64>| value.map_or(Value::Null, Value::Integer);
    match column {
        "title" => text(&item.title),
        "artist" => text(&item.artist),
        "album" => text(&item.album),
        "albumartist" => optional_text(&item.albumartist),
        "genre" => optional_text(&item.genre),
        "year" => number(item.year.map(i64::from)),
        "track" => number(item.track.map(i64::from)),
        _ => number(item.disc.map(i64::from)),
    }
}

/// Compare the core catalog fields that `modify` can change.
#[must_use]
pub fn core_field_changes(before: &Item, after: &Item) -> Vec<FieldChange> {
    CORE_FIELDS
        .into_iter()
        .filter_map(|field| {
            let (old, new) = (
                core_field_value(before, field),
                core_field_value(after, field),
            );
            (old != new).then(|| FieldChange {
                field,
                before: json_value(&old),
                after: json_value(&new),
            })
        })
        .collect()
}

/// One field change in a [`ItemModification`] preview.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FieldChange {
    pub field: &'static str,
    pub before: serde_json::Value,
    pub after: serde_json::Value,
}

/// The changes that [`Library::modify_items`] would make to one item.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ItemModification {
    pub item_id: i64,
    pub path: PathBuf,
    pub changes: Vec<FieldChange>,
    /// Stored track identifiers that the change clears.
    pub clears_track_identifiers: bool,
    /// Stored release identifiers that the change clears.
    pub clears_release_identifiers: bool,
}

/// Preview [`Library::modify_items`] without a database write.
///
/// The result contains only items with at least one changed field. It uses the same
/// validation, comparison, and identifier rules as the write.
pub fn preview_modifications(items: &[Item], fields: &[String]) -> Result<Vec<ItemModification>> {
    let modifications = parse_modifications(fields)?;
    let mut previews = Vec::new();
    for item in items {
        let item_id = item
            .id
            .ok_or_else(|| Error::Query("a matched item has no database ID".into()))?;
        let changed = modifications
            .iter()
            .filter(|modification| modification.current_value(item) != modification.value)
            .collect::<Vec<_>>();
        if changed.is_empty() {
            continue;
        }
        let mut track = item.track;
        let mut disc = item.disc;
        for change in &changed {
            let position = match change.column {
                "track" => &mut track,
                "disc" => &mut disc,
                _ => continue,
            };
            *position = match change.value {
                Value::Integer(value) => Some(u32::try_from(value).map_err(|_error| {
                    Error::Query("The position is outside the permitted range.".into())
                })?),
                _ => None,
            };
        }
        validate_metadata_positions(track, disc, &item.extended)?;
        let changes_column = |columns: &[&str]| {
            changed
                .iter()
                .any(|modification| columns.contains(&modification.column))
        };
        let albumartist_after = changed
            .iter()
            .find(|modification| modification.column == "albumartist")
            .map_or_else(
                || item.albumartist.is_some(),
                |modification| modification.value != Value::Null,
            );
        let has_identifier = |kinds: &[&str], stored: &Option<ExternalId>| {
            stored.is_some()
                || item
                    .extended
                    .external_ids
                    .iter()
                    .any(|id| kinds.contains(&id.kind.as_str()))
        };
        previews.push(ItemModification {
            item_id,
            path: item.path.clone(),
            changes: changed
                .iter()
                .map(|modification| FieldChange {
                    field: modification.column,
                    before: json_value(&modification.current_value(item)),
                    after: json_value(&modification.value),
                })
                .collect(),
            clears_track_identifiers: changes_column(&["title", "artist", "track", "disc"])
                && has_identifier(
                    &["recording", "track", "release_track", "release-track"],
                    &item.track_external_id,
                ),
            clears_release_identifiers: (changes_column(&["album", "albumartist", "year"])
                || changes_column(&["artist"]) && !albumartist_after)
                && has_identifier(&["release", "legacy"], &item.release_external_id),
        });
    }
    Ok(previews)
}

fn json_value(value: &Value) -> serde_json::Value {
    match value {
        Value::Text(text) => serde_json::Value::from(text.as_str()),
        Value::Integer(number) => serde_json::Value::from(*number),
        _ => serde_json::Value::Null,
    }
}

fn changed_modifications(
    transaction: &Transaction<'_>,
    id: i64,
    modifications: &[Modification],
) -> Result<Vec<Modification>> {
    let mut changed = Vec::with_capacity(modifications.len());
    for modification in modifications {
        // The column comes from the fixed list in `parse_modifications`.
        let unchanged: bool = transaction
            .query_row(
                &format!(
                    "SELECT {} IS ?1 FROM items WHERE id = ?2",
                    modification.column
                ),
                params![modification.value, id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                Error::Query(format!(
                    "item {id} no longer exists; no items were modified"
                ))
            })?;
        if !unchanged {
            changed.push(modification.clone());
        }
    }
    Ok(changed)
}

fn parse_modifications(fields: &[String]) -> Result<Vec<Modification>> {
    if fields.is_empty() {
        return Err(Error::Query("at least one field=value is required".into()));
    }

    let mut modifications = Vec::with_capacity(fields.len());
    for field in fields {
        let (key, value) = field
            .split_once('=')
            .ok_or_else(|| Error::Query(format!("expected field=value: {field}")))?;
        let (column, value) = match key {
            "title" | "artist" | "album" => {
                if value.trim().is_empty() {
                    return Err(Error::Query(format!("{key} cannot be empty")));
                }
                let column = match key {
                    "title" => "title",
                    "artist" => "artist",
                    _ => "album",
                };
                (column, Value::Text(value.to_string()))
            }
            "albumartist" | "genre" => {
                let column = if key == "albumartist" {
                    "albumartist"
                } else {
                    "genre"
                };
                (
                    column,
                    if value.is_empty() {
                        Value::Null
                    } else {
                        Value::Text(value.to_string())
                    },
                )
            }
            "year" => ("year", parse_optional_number::<i32>(key, value)?),
            "track" => ("track", parse_optional_number::<u32>(key, value)?),
            "disc" => ("disc", parse_optional_number::<u32>(key, value)?),
            _ => return Err(Error::Query(format!("field cannot be modified: {key}"))),
        };
        if modifications
            .iter()
            .any(|modification: &Modification| modification.column == column)
        {
            return Err(Error::Query(format!(
                "field is specified more than once: {key}"
            )));
        }
        modifications.push(Modification { column, value });
    }
    Ok(modifications)
}

fn parse_optional_number<T>(field: &str, value: &str) -> Result<Value>
where
    T: std::str::FromStr + Into<i64>,
{
    if value.is_empty() {
        return Ok(Value::Null);
    }
    let number = value
        .parse::<T>()
        .map_err(|_error| Error::Query(format!("{field} must be a whole number or empty")))?
        .into();
    if field == "year" && !(1..=9999).contains(&number) {
        return Err(Error::Query("The year must be between 1 and 9999.".into()));
    }
    if number == 0 {
        return Err(Error::Query(format!(
            "The {field} number must be positive."
        )));
    }
    Ok(Value::Integer(number))
}

fn reconcile_album_membership(transaction: &Transaction<'_>, ids: &[i64]) -> Result<()> {
    for id in ids {
        let (current_album_id, album_name, albumartist, year, added, singleton): (
            Option<i64>,
            String,
            String,
            Option<i32>,
            String,
            bool,
        ) = transaction.query_row(
            "SELECT album_id, album, COALESCE(albumartist, artist), year, added, singleton
             FROM items WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        if singleton {
            if current_album_id.is_some() {
                transaction.execute("UPDATE items SET album_id = NULL WHERE id = ?1", [id])?;
            }
            continue;
        }
        let current_matches = if let Some(album_id) = current_album_id {
            transaction.query_row(
                "SELECT EXISTS(
                        SELECT 1 FROM albums
                        WHERE id = ?1 AND album = ?2 AND albumartist = ?3 AND year IS ?4
                    )",
                params![album_id, album_name, albumartist, year],
                |row| row.get::<_, bool>(0),
            )?
        } else {
            false
        };
        if current_matches {
            continue;
        }

        let album_id = transaction
            .query_row(
                "SELECT id FROM albums
                 WHERE album = ?1 AND albumartist = ?2 AND year IS ?3 AND external_release_id IS NULL LIMIT 1",
                params![album_name, albumartist, year],
                |row| row.get(0),
            )
            .optional()?
            .map_or_else(
                || {
                    let album = Album {
                        id: None,
                        album: album_name,
                        albumartist,
                        year,
                        artpath: None,
                        external_id: None,
                        added: parse_datetime(&added)?,
                        extended: crate::ExtendedMetadata::default(),
                    };
                    find_or_insert_album(transaction, &album)
                },
                Ok,
            )?;
        transaction.execute(
            "UPDATE items SET album_id = ?1 WHERE id = ?2",
            params![album_id, id],
        )?;
    }
    transaction.execute(
        "DELETE FROM albums WHERE NOT EXISTS(
            SELECT 1 FROM items WHERE items.album_id = albums.id
        )",
        [],
    )?;
    cleanup_orphan_metadata(transaction)?;
    Ok(())
}

#[allow(clippy::fn_params_excessive_bools)] // Each flag identifies a distinct type of external ID.
fn invalidate_external_ids(
    transaction: &Transaction<'_>,
    item_id: i64,
    track_identity: bool,
    release_identity: bool,
    artist_changed: bool,
    album_artist_changed: bool,
) -> Result<()> {
    if artist_changed || album_artist_changed {
        transaction.execute("DELETE FROM library_external_ids WHERE entity_type='item' AND entity_id=?1 AND ((?2 AND kind='artist') OR (?3 AND kind IN ('album-artist','album_artist')))",params![item_id,artist_changed,album_artist_changed])?;
    }
    if track_identity || release_identity {
        // Keep prior edition evidence intact for other files that share the old release.
        let item =
            transaction.query_row("SELECT * FROM items WHERE id=?1", [item_id], row_to_item)?;
        let recording = ensure_normalized_singleton(transaction, item_id, &item, None)?;
        transaction.execute("UPDATE recording_assets SET recording_id=?1,release_track_id=NULL WHERE asset_id IN (SELECT asset_id FROM item_assets WHERE item_id=?2 AND relationship='audio') AND relationship='audio'",params![recording,item_id])?;
    }
    if track_identity {
        transaction.execute(
            "DELETE FROM library_external_ids
             WHERE entity_type = 'item' AND entity_id = ?1
               AND kind IN ('recording', 'track', 'release_track', 'release-track')",
            [item_id],
        )?;
    }
    if release_identity {
        transaction.execute(
            "DELETE FROM library_external_ids
             WHERE entity_type = 'item' AND entity_id = ?1 AND kind IN ('release', 'legacy','release-track','release_track','release-group','release_group')",
            [item_id],
        )?;
    }
    Ok(())
}

fn cleanup_orphan_metadata(transaction: &Transaction<'_>) -> Result<()> {
    for (table, entity_type, entity_table) in [
        ("entity_metadata", "item", "items"),
        ("entity_metadata", "album", "albums"),
        ("library_external_ids", "item", "items"),
        ("library_external_ids", "album", "albums"),
    ] {
        let sql = format!(
            "DELETE FROM {table}
             WHERE entity_type = ?1
               AND NOT EXISTS (SELECT 1 FROM {entity_table}
                               WHERE {entity_table}.id = {table}.entity_id)"
        );
        transaction.execute(&sql, [entity_type])?;
    }
    Ok(())
}

fn database_path_for_write(path: &Path) -> Result<PathBuf> {
    let database = match std::fs::canonicalize(path) {
        Ok(database) => database,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Ok(_) => {
                    return Err(Error::Lease(format!(
                        "database path cannot resolve to an existing file: {}: {error}",
                        path.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let name = path.file_name().ok_or_else(|| {
                Error::Lease(format!("database path has no filename: {}", path.display()))
            })?;
            std::fs::canonicalize(parent)?.join(name)
        }
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        match std::fs::metadata(&database) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() > 1 => {
                return Err(Error::Lease(format!(
                    "database has multiple hard links. Use a separate database copy: {}",
                    database.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(database)
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.create_scalar_function(
        "unicode_fold",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            Ok(context
                .get::<Option<String>>(0)?
                .map(|s| crate::naming::collision_key(&s)))
        },
    )?;
    conn.create_scalar_function(
        "regexp",
        2,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let pattern = context.get::<String>(0)?;
            let value = context.get::<Option<String>>(1)?;
            let expression = context.get_or_create_aux(0, |_value| {
                #[cfg(test)]
                REGEXP_COMPILATIONS.with(|count| count.set(count.get() + 1));
                regex::Regex::new(&pattern)
            })?;
            Ok(value.is_some_and(|value| expression.is_match(&value)))
        },
    )?;
    Ok(())
}

fn find_or_insert_album(transaction: &Transaction<'_>, album: &Album) -> Result<i64> {
    let artpath = album.artpath.as_deref().map(path_to_storage).transpose()?;
    let existing = if let Some(external_id) = &album.external_id {
        transaction
            .query_row(
                "SELECT id FROM albums
                 WHERE metadata_provider = ?1 AND external_release_id = ?2 LIMIT 1",
                params![external_id.provider, external_id.value],
                |row| row.get(0),
            )
            .optional()?
    } else {
        transaction
            .query_row(
                "SELECT id FROM albums
                 WHERE album = ?1 AND albumartist = ?2 AND year IS ?3 AND external_release_id IS NULL LIMIT 1",
                params![album.album, album.albumartist, album.year],
                |row| row.get(0),
            )
            .optional()?
    };
    if let Some(id) = existing {
        transaction.execute(
            "UPDATE albums SET album = ?1, albumartist = ?2, year = ?3,
             artpath = COALESCE(?4, artpath) WHERE id = ?5",
            params![album.album, album.albumartist, album.year, artpath, id,],
        )?;
        save_extended_metadata(transaction, "album", id, &album.extended)?;
        save_external_ids(
            transaction,
            "album",
            id,
            album
                .extended
                .external_ids
                .iter()
                .chain(album.external_id.iter()),
        )?;
        return Ok(id);
    }

    let (provider, external_id) = split_external_id(album.external_id.as_ref());
    transaction.execute(
        "INSERT INTO albums
         (album, albumartist, year, artpath, mb_albumid, added,
          metadata_provider, external_release_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            album.album,
            album.albumartist,
            album.year,
            artpath,
            musicbrainz_id(album.external_id.as_ref()),
            crate::format_timestamp(album.added),
            provider,
            external_id,
        ],
    )?;
    let id = transaction.last_insert_rowid();
    save_extended_metadata(transaction, "album", id, &album.extended)?;
    save_external_ids(
        transaction,
        "album",
        id,
        album
            .extended
            .external_ids
            .iter()
            .chain(album.external_id.iter()),
    )?;
    Ok(id)
}

fn insert_item(
    transaction: &Transaction<'_>,
    item: &Item,
    album_id: Option<i64>,
    mtime: Timestamp,
) -> Result<i64> {
    let path = path_to_storage(&item.path)?;
    let provider = item
        .release_external_id
        .as_ref()
        .or(item.track_external_id.as_ref())
        .map(|id| id.provider.as_str());
    transaction.execute(
        "INSERT INTO items
         (album_id, path, title, artist, album, albumartist, genre, year, track, disc,
          format, bitrate, length, mb_trackid, mb_albumid, added, mtime, file_size,
          metadata_provider, external_track_id, external_release_id, singleton)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![
            album_id,
            path,
            item.title,
            item.artist,
            item.album,
            item.albumartist,
            item.genre,
            item.year,
            item.track,
            item.disc,
            item.format.as_str(),
            item.bitrate,
            item.length,
            musicbrainz_id(item.track_external_id.as_ref()),
            musicbrainz_id(item.release_external_id.as_ref()),
            crate::format_timestamp(item.added),
            crate::format_timestamp(mtime),
            item.file_size,
            provider,
            item.track_external_id.as_ref().map(|id| id.value.as_str()),
            item.release_external_id
                .as_ref()
                .map(|id| id.value.as_str()),
            item.singleton,
        ],
    )?;
    let id = transaction.last_insert_rowid();
    save_extended_metadata(transaction, "item", id, &item.extended)?;
    save_external_ids(
        transaction,
        "item",
        id,
        item.extended.external_ids.iter().chain(
            item.track_external_id
                .iter()
                .chain(item.release_external_id.iter()),
        ),
    )?;
    Ok(id)
}

fn hydrate_items(conn: &Connection, items: &mut [Item]) -> Result<()> {
    for page in items.chunks_mut(METADATA_BATCH_SIZE) {
        let ids = page.iter().filter_map(|item| item.id).collect::<Vec<_>>();
        let mut metadata = load_extended_metadata_batch(conn, "item", &ids)?;
        for item in page {
            if let Some(id) = item.id {
                item.extended = metadata.remove(&id).unwrap_or_default();
            }
        }
    }
    Ok(())
}

fn hydrate_albums(conn: &Connection, albums: &mut [Album]) -> Result<()> {
    for page in albums.chunks_mut(METADATA_BATCH_SIZE) {
        let ids = page.iter().filter_map(|album| album.id).collect::<Vec<_>>();
        let mut metadata = load_extended_metadata_batch(conn, "album", &ids)?;
        for album in page {
            if let Some(id) = album.id {
                album.extended = metadata.remove(&id).unwrap_or_default();
            }
        }
    }
    Ok(())
}

fn save_tag_metadata_snapshot(
    transaction: &Transaction<'_>,
    id: i64,
    incoming: &ExtendedMetadata,
) -> Result<()> {
    let stored = load_extended_metadata(transaction, "item", id)?;
    let mut metadata = incoming.clone();
    for (field, value) in stored.flexible_fields {
        if !crate::tags::is_native_flexible_field(&field) {
            metadata.flexible_fields.entry(field).or_insert(value);
        }
    }
    // Tag refresh preserves the catalog's ID policy after identity invalidation.
    metadata.external_ids = stored.external_ids;
    save_extended_metadata(transaction, "item", id, &metadata)
}

fn synchronize_modified_metadata(
    transaction: &Transaction<'_>,
    id: i64,
    modifications: &[Modification],
) -> Result<()> {
    let (artist, albumartist, genre, year, track, disc) = transaction.query_row(
        "SELECT artist, albumartist, genre, year, track, disc FROM items WHERE id = ?1",
        [id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i32>>(3)?,
                row.get::<_, Option<u32>>(4)?,
                row.get::<_, Option<u32>>(5)?,
            ))
        },
    )?;
    let changed = |column| modifications.iter().any(|change| change.column == column);
    let mut metadata = load_extended_metadata(transaction, "item", id)?;
    if changed("artist") {
        metadata.artists = vec![artist];
    }
    if changed("albumartist") || changed("artist") && albumartist.is_none() {
        metadata.album_artists = albumartist.into_iter().collect();
    }
    if changed("genre") {
        metadata.genres = genre.into_iter().collect();
    }
    if changed("year") {
        metadata.date = crate::PartialDate {
            year,
            month: None,
            day: None,
        };
    }
    validate_metadata_positions(track, disc, &metadata)?;
    save_extended_metadata(transaction, "item", id, &metadata)
}

fn validate_metadata_positions(
    track: Option<u32>,
    disc: Option<u32>,
    metadata: &ExtendedMetadata,
) -> Result<()> {
    for (name, position, total) in [
        ("track", track, metadata.track_total),
        ("disc", disc, metadata.disc_total),
    ] {
        if position == Some(0)
            || total == Some(0)
            || position
                .zip(total)
                .is_some_and(|(position, total)| position > total)
        {
            return Err(Error::Import(format!(
                "{name} position and total must be positive, and position must not exceed total"
            )));
        }
    }
    Ok(())
}

fn save_extended_metadata(
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: i64,
    metadata: &ExtendedMetadata,
) -> Result<()> {
    transaction.execute(
        "DELETE FROM entity_metadata WHERE entity_type = ?1 AND entity_id = ?2",
        params![entity_type, entity_id],
    )?;
    let core = serde_json::to_string(metadata)
        .map_err(|error| Error::Database(format!("cannot serialize extended metadata: {error}")))?;
    transaction.execute(
        "INSERT INTO entity_metadata
         (entity_type, entity_id, field, ordinal, value_type, value_json)
         VALUES (?1, ?2, '__core', 0, 'string', ?3)",
        params![entity_type, entity_id, core],
    )?;
    for (field, value) in &metadata.flexible_fields {
        validate_flexible_field_name(field)?;
        let json = serde_json::to_string(value).map_err(|error| {
            Error::Database(format!(
                "cannot serialize flexible metadata field {field}: {error}"
            ))
        })?;
        transaction.execute(
            "INSERT INTO entity_metadata
             (entity_type, entity_id, field, ordinal, value_type, value_json)
             VALUES (?1, ?2, ?3, 0, ?4, ?5)",
            params![
                entity_type,
                entity_id,
                field,
                flexible_value_type(value),
                json
            ],
        )?;
    }
    Ok(())
}

fn save_external_ids<'a>(
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: i64,
    ids: impl Iterator<Item = &'a ExternalId>,
) -> Result<()> {
    transaction.execute(
        "DELETE FROM library_external_ids WHERE entity_type = ?1 AND entity_id = ?2",
        params![entity_type, entity_id],
    )?;
    let mut seen = HashSet::new();
    for id in ids {
        if id.provider.trim().is_empty() || id.value.trim().is_empty() {
            return Err(Error::Import(
                "external ID provider and value cannot be empty".into(),
            ));
        }
        let kind = if id.kind.is_empty() {
            "unknown"
        } else {
            &id.kind
        };
        if seen.insert((id.provider.as_str(), kind, id.value.as_str())) {
            transaction.execute(
                "INSERT INTO library_external_ids
                 (entity_type, entity_id, provider, kind, value)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![entity_type, entity_id, id.provider, kind, id.value],
            )?;
        }
    }
    Ok(())
}

fn load_extended_metadata(
    conn: &Connection,
    entity_type: &str,
    entity_id: i64,
) -> Result<ExtendedMetadata> {
    Ok(
        load_extended_metadata_batch(conn, entity_type, &[entity_id])?
            .remove(&entity_id)
            .unwrap_or_default(),
    )
}

fn load_extended_metadata_batch(
    conn: &Connection,
    entity_type: &str,
    ids: &[i64],
) -> Result<HashMap<i64, ExtendedMetadata>> {
    let mut metadata = ids
        .iter()
        .map(|id| (*id, ExtendedMetadata::default()))
        .collect::<HashMap<_, _>>();
    if ids.is_empty() {
        return Ok(metadata);
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let parameters = std::iter::once(Value::Text(entity_type.to_string()))
        .chain(ids.iter().map(|id| Value::Integer(*id)))
        .collect::<Vec<_>>();
    let mut statement = conn.prepare_cached(&format!(
        "SELECT entity_id, field, value_json FROM entity_metadata
         WHERE entity_type = ? AND entity_id IN ({placeholders})
         ORDER BY entity_id, field != '__core', field, ordinal"
    ))?;
    let rows = statement.query_map(params_from_iter(&parameters), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (id, field, json) = row?;
        if field == "__core" {
            let value = serde_json::from_str(&json)
                .map_err(|error| Error::Recovery(format!("invalid stored metadata: {error}")))?;
            metadata.insert(id, value);
        } else {
            let value = serde_json::from_str::<FlexibleValue>(&json).map_err(|error| {
                Error::Recovery(format!("invalid flexible field {field}: {error}"))
            })?;
            metadata
                .entry(id)
                .or_default()
                .flexible_fields
                .insert(field, value);
        }
    }
    for value in metadata.values_mut() {
        value.external_ids.clear();
    }
    let mut statement = conn.prepare_cached(&format!(
        "SELECT entity_id, provider, kind, value FROM library_external_ids
         WHERE entity_type = ? AND entity_id IN ({placeholders})
         ORDER BY entity_id, provider, kind, value"
    ))?;
    let rows = statement.query_map(params_from_iter(&parameters), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            ExternalId {
                provider: row.get(1)?,
                kind: row.get(2)?,
                value: row.get(3)?,
            },
        ))
    })?;
    for row in rows {
        let (id, external_id) = row?;
        metadata
            .entry(id)
            .or_default()
            .external_ids
            .push(external_id);
    }
    Ok(metadata)
}

const fn flexible_value_type(value: &FlexibleValue) -> &'static str {
    match value {
        FlexibleValue::String(_) => "string",
        FlexibleValue::Integer(_) => "integer",
        FlexibleValue::Float(_) => "float",
        FlexibleValue::Boolean(_) => "boolean",
        FlexibleValue::Date(_) => "date",
        FlexibleValue::StringList(_) => "string_list",
    }
}

fn validate_flexible_field_name(field: &str) -> Result<()> {
    if field.is_empty()
        || field == "__core"
        || !field
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        Err(Error::Query(format!(
            "invalid flexible field name: {field}"
        )))
    } else {
        Ok(())
    }
}

fn ensure_normalized_album(
    transaction: &Transaction<'_>,
    album_id: i64,
    album: &Album,
    evidence: Option<&ClaimSource>,
) -> Result<String> {
    if let Some(existing) = transaction.query_row(
        "SELECT canonical_release_id FROM albums WHERE id = ?1",
        [album_id],
        |row| row.get::<_, Option<String>>(0),
    )? {
        return Ok(existing);
    }

    let release_id = if let Some(external) = &album.external_id {
        transaction
            .query_row(
                "SELECT entity_id FROM external_ids
                 WHERE provider = ?1 AND entity_type = 'release' AND external_id = ?2",
                params![external.provider, external.value],
                |row| row.get::<_, String>(0),
            )
            .optional()?
    } else {
        None
    };
    if let Some(release_id) = release_id {
        transaction.execute(
            "UPDATE albums SET canonical_release_id = ?1 WHERE id = ?2",
            params![release_id, album_id],
        )?;
        return Ok(release_id);
    }

    let now = crate::format_timestamp(Timestamp::now());
    let release_group_id = uuid::Uuid::new_v4().to_string();
    let release_id = uuid::Uuid::new_v4().to_string();
    let release_date = album.year.map(|year| format!("{year:04}"));
    transaction.execute(
        "INSERT INTO release_groups (id, title, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3)",
        params![release_group_id, album.album, now],
    )?;
    transaction.execute(
        "INSERT INTO releases
         (id, release_group_id, title, release_date, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![release_id, release_group_id, album.album, release_date, now],
    )?;
    attach_single_artist_credit(
        transaction,
        "release-group",
        &release_group_id,
        "primary",
        &album.albumartist,
    )?;
    attach_single_artist_credit(
        transaction,
        "release",
        &release_id,
        "primary",
        &album.albumartist,
    )?;
    if let Some(external) = &album.external_id {
        transaction.execute(
            "INSERT INTO external_ids
             (entity_type, entity_id, provider, external_id, data_license)
             VALUES ('release', ?1, ?2, ?3, ?4)",
            params![
                release_id,
                external.provider,
                external.value,
                provider_license(&external.provider)
            ],
        )?;
    }
    insert_import_claim(
        transaction,
        "release-group",
        &release_group_id,
        "title",
        &album.album,
        evidence,
    )?;
    insert_import_claim(
        transaction,
        "release",
        &release_id,
        "title",
        &album.album,
        evidence,
    )?;
    if let Some(date) = &release_date {
        insert_import_claim(
            transaction,
            "release",
            &release_id,
            "release-date",
            date,
            evidence.filter(|e| e.year),
        )?;
    }
    transaction.execute(
        "UPDATE albums SET canonical_release_id = ?1 WHERE id = ?2",
        params![release_id, album_id],
    )?;
    Ok(release_id)
}

#[allow(clippy::too_many_lines)]
fn ensure_normalized_item(
    transaction: &Transaction<'_>,
    item_id: i64,
    release_id: &str,
    item: &Item,
    evidence: Option<&ClaimSource>,
) -> Result<(String, String)> {
    let disc = item.disc.unwrap_or(1).max(1);
    let medium_id = transaction
        .query_row(
            "SELECT id FROM media WHERE release_id = ?1 AND position = ?2",
            params![release_id, disc],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    transaction.execute(
        "INSERT OR IGNORE INTO media (id, release_id, position, track_count)
         VALUES (?1, ?2, ?3, 0)",
        params![medium_id, release_id, disc],
    )?;

    let recording_id = if let Some(external) = &item.track_external_id {
        transaction
            .query_row(
                "SELECT entity_id FROM external_ids
                 WHERE provider = ?1 AND entity_type = 'recording' AND external_id = ?2",
                params![external.provider, external.value],
                |row| row.get::<_, String>(0),
            )
            .optional()?
    } else {
        None
    }
    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = crate::format_timestamp(Timestamp::now());
    transaction.execute(
        "INSERT OR IGNORE INTO recordings
         (id, title, duration_ms, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![
            recording_id,
            item.title,
            (item.length * 1000.0).round() as u64,
            now
        ],
    )?;
    attach_single_artist_credit(
        transaction,
        "recording",
        &recording_id,
        "performance",
        &item.artist,
    )?;
    if let Some(external) = &item.track_external_id {
        transaction.execute(
            "INSERT OR IGNORE INTO external_ids
             (entity_type, entity_id, provider, external_id, data_license)
             VALUES ('recording', ?1, ?2, ?3, ?4)",
            params![
                recording_id,
                external.provider,
                external.value,
                provider_license(&external.provider)
            ],
        )?;
    }

    let next_position: u32 = transaction.query_row(
        "SELECT COALESCE(MAX(position), 0) + 1 FROM release_tracks WHERE medium_id = ?1",
        [&medium_id],
        |row| row.get(0),
    )?;
    let preferred = item.track.unwrap_or(next_position).max(1);
    let occupied: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM release_tracks WHERE medium_id = ?1 AND position = ?2)",
        params![medium_id, preferred],
        |row| row.get(0),
    )?;
    let position = if occupied { next_position } else { preferred };
    let release_track_id = uuid::Uuid::new_v4().to_string();
    transaction.execute(
        "INSERT INTO release_tracks
         (id, medium_id, recording_id, position, printed_position, title, length_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            release_track_id,
            medium_id,
            recording_id,
            position,
            item.track.map(|track| track.to_string()),
            item.title,
            (item.length * 1000.0).round() as u64
        ],
    )?;
    attach_single_artist_credit(
        transaction,
        "release-track",
        &release_track_id,
        "credited",
        &item.artist,
    )?;
    transaction.execute(
        "UPDATE media SET track_count = (
             SELECT COUNT(*) FROM release_tracks WHERE medium_id = ?1
         ) WHERE id = ?1",
        [&medium_id],
    )?;
    transaction.execute(
        "UPDATE items SET release_track_id = ?1, recording_id = ?2 WHERE id = ?3",
        params![release_track_id, recording_id, item_id],
    )?;
    insert_import_claim(
        transaction,
        "recording",
        &recording_id,
        "title",
        &item.title,
        evidence,
    )?;
    insert_import_claim(
        transaction,
        "release-track",
        &release_track_id,
        "title",
        &item.title,
        evidence,
    )?;
    Ok((release_track_id, recording_id))
}

fn ensure_normalized_singleton(
    transaction: &Transaction<'_>,
    item_id: i64,
    item: &Item,
    evidence: Option<&ClaimSource>,
) -> Result<String> {
    let recording_id = if let Some(external) = &item.track_external_id {
        transaction
            .query_row(
                "SELECT entity_id FROM external_ids
                 WHERE provider = ?1 AND entity_type = 'recording' AND external_id = ?2",
                params![external.provider, external.value],
                |row| row.get::<_, String>(0),
            )
            .optional()?
    } else {
        None
    }
    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = crate::format_timestamp(Timestamp::now());
    transaction.execute(
        "INSERT OR IGNORE INTO recordings
         (id, title, duration_ms, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![
            recording_id,
            item.title,
            (item.length * 1000.0).round() as u64,
            now
        ],
    )?;
    attach_single_artist_credit(
        transaction,
        "recording",
        &recording_id,
        "performance",
        &item.artist,
    )?;
    if let Some(external) = &item.track_external_id {
        transaction.execute(
            "INSERT OR IGNORE INTO external_ids
             (entity_type, entity_id, provider, external_id, data_license)
             VALUES ('recording', ?1, ?2, ?3, ?4)",
            params![
                recording_id,
                external.provider,
                external.value,
                provider_license(&external.provider)
            ],
        )?;
    }
    transaction.execute(
        "UPDATE items SET release_track_id = NULL, recording_id = ?1 WHERE id = ?2",
        params![recording_id, item_id],
    )?;
    insert_import_claim(
        transaction,
        "recording",
        &recording_id,
        "title",
        &item.title,
        evidence,
    )?;
    Ok(recording_id)
}

fn attach_single_artist_credit(
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: &str,
    relationship: &str,
    display_name: &str,
) -> Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM entity_artist_credits
         WHERE entity_type = ?1 AND entity_id = ?2 AND relationship = ?3)",
        params![entity_type, entity_id, relationship],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(());
    }
    let artist_id = transaction
        .query_row(
            "SELECT id FROM artists WHERE name = ?1 ORDER BY id LIMIT 1",
            [display_name],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = crate::format_timestamp(Timestamp::now());
    transaction.execute(
        "INSERT OR IGNORE INTO artists (id, name, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3)",
        params![artist_id, display_name, now],
    )?;
    let credit_id = uuid::Uuid::new_v4().to_string();
    transaction.execute(
        "INSERT INTO artist_credits (id, display_name) VALUES (?1, ?2)",
        params![credit_id, display_name],
    )?;
    transaction.execute(
        "INSERT INTO artist_credit_names
         (credit_id, position, artist_id, credited_name, join_phrase)
         VALUES (?1, 0, ?2, ?3, '')",
        params![credit_id, artist_id, display_name],
    )?;
    transaction.execute(
        "INSERT INTO entity_artist_credits
         (entity_type, entity_id, credit_id, relationship)
         VALUES (?1, ?2, ?3, ?4)",
        params![entity_type, entity_id, credit_id, relationship],
    )?;
    Ok(())
}

struct ClaimSource {
    provider: String,
    reference: String,
    year: bool,
}

fn record_selection(
    tx: &Transaction<'_>,
    selected: &crate::import::ProviderSelection,
) -> Result<ClaimSource> {
    let candidate = &selected.candidate;
    let provider = &candidate.provider;
    let reference = if selected.singleton {
        format!(
            "track:{}",
            candidate
                .tracks
                .first()
                .map_or("", |t| t.external_id.as_str())
        )
    } else {
        format!("release:{}", candidate.external_id)
    };
    let payload =
        serde_json::to_vec(&serde_json::json!({"selected":candidate,"scanned":selected.scanned}))?;
    let hash = crate::asset::sha256_bytes(&payload);
    tx.execute(
        "INSERT OR IGNORE INTO provider_snapshots
         (id,provider,request_key,retrieved_at,data_license,content_sha256,payload,complete)
         VALUES (?1,?2,?3,?4,?5,?6,?7,1)",
        params![
            uuid::Uuid::new_v4().to_string(),
            provider,
            reference,
            crate::format_timestamp(Timestamp::now()),
            provider_license(provider),
            hash,
            payload
        ],
    )?;
    Ok(ClaimSource {
        provider: provider.clone(),
        reference: format!("{reference}#{hash}"),
        year: candidate.year.is_some(),
    })
}

fn insert_import_claim(
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: &str,
    field: &str,
    value: &str,
    evidence: Option<&ClaimSource>,
) -> Result<()> {
    let claim_id = uuid::Uuid::new_v4().to_string();
    let now = crate::format_timestamp(Timestamp::now());
    let value_json = serde_json::to_string(value)?;
    transaction.execute(
        "INSERT INTO metadata_claims
         (id, entity_type, entity_id, field, value_state, value_json,
          source_kind, retrieved_at, confidence, data_license, locked,source_provider,source_reference)
         VALUES (?1, ?2, ?3, ?4, 'known', ?5, ?7, ?6, 0.5, ?8, 0,?9,?10)",
        params![claim_id, entity_type, entity_id, field, value_json, now,
            if evidence.is_some() {"provider"}else{"local-tags"},
            evidence.map_or("user-owned",|e|provider_license(&e.provider)),
            evidence.map(|e|&e.provider),evidence.map(|e|&e.reference)],
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO canonical_values
         (entity_type, entity_id, field, value_state, value_json,
          winning_claim_id, policy_version, resolved_at)
         VALUES (?1, ?2, ?3, 'known', ?4, ?5, 1, ?6)",
        params![entity_type, entity_id, field, value_json, claim_id, now],
    )?;
    Ok(())
}

fn provider_license(provider: &str) -> &'static str {
    match provider {
        "musicbrainz" | "discogs-dump" => "CC0-1.0",
        _ => "source-specific",
    }
}

/// Compare each published file with its staging evidence before the catalog can claim it.
fn require_published_assets<'a>(
    connection: &Connection,
    operation_id: &str,
    assets: impl Iterator<Item = &'a PreparedAsset>,
) -> Result<()> {
    let mut statement = connection.prepare(
        "SELECT destination_path, owned_identity, content_hash, sha256, state
         FROM operation_files WHERE operation_id = ?1",
    )?;
    let mut rows = statement.query([operation_id])?;
    let assets = assets
        .map(|asset| (asset.path.as_path(), asset))
        .collect::<HashMap<_, _>>();
    while let Some(row) = rows.next()? {
        let path = PathBuf::from(row.get::<_, String>(0)?);
        let Some(asset) = assets.get(path.as_path()) else {
            return Err(Error::Import(
                "The journal destination has no matching asset.".into(),
            ));
        };
        let parent = path
            .parent()
            .ok_or_else(|| Error::Import("The destination has no parent.".into()))?;
        let metadata = AnchoredRoot::open(parent)?.entry_metadata(&path)?;
        if row.get::<_, String>(4)? != "finalized"
            || asset.verification_state != "verified"
            || asset.entry_identity.as_deref() != Some(&file_identity(&metadata))
            || row.get::<_, Option<String>>(1)? != asset.entry_identity
            || row.get::<_, Option<String>>(2)? != asset.blake3
            || row.get::<_, Option<String>>(3)? != asset.sha256
        {
            return Err(Error::Import(format!(
                "The destination changed at {}.",
                path.display()
            )));
        }
    }
    Ok(())
}

fn prepare_import_assets(album: Option<&Album>, items: &[Item]) -> Result<Vec<PreparedAsset>> {
    let mut assets = Vec::with_capacity(
        items.len() + usize::from(album.is_some_and(|album| album.artpath.is_some())),
    );
    for item in items {
        assets.push(prepare_asset(&item.path, "audio")?);
    }
    if let Some(artwork) = album.and_then(|album| album.artpath.as_ref()) {
        assets.push(prepare_asset(artwork, "artwork")?);
    }
    Ok(assets)
}

fn unverified_asset(path: &Path, role: &'static str) -> PreparedAsset {
    PreparedAsset {
        id: uuid::Uuid::new_v4().to_string(),
        path: path.to_path_buf(),
        role,
        verification_state: "unverified",
        byte_size: None,
        blake3: None,
        sha256: None,
        mtime: None,
        entry_identity: None,
        media_json: None,
        audio_essence_hash: None,
    }
}

fn prepare_asset(path: &Path, role: &'static str) -> Result<PreparedAsset> {
    let before = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(unverified_asset(path, role));
        }
        Err(error) => return Err(error.into()),
    };
    let before_content = std::fs::metadata(path)?;
    if !before_content.is_file() {
        return Err(Error::Import(format!(
            "The asset at {} is not a regular file.",
            path.display()
        )));
    }
    let identity = file_identity(&before);
    let digests = digest_file(path)?;
    let after = std::fs::symlink_metadata(path)?;
    let after_content = std::fs::metadata(path)?;
    if file_identity(&after) != identity
        || file_identity(&before_content) != file_identity(&after_content)
        || before_content.len() != digests.byte_size()
        || after_content.len() != digests.byte_size()
    {
        return Err(Error::Import(format!(
            "asset changed while calculating persistent identity: {}",
            path.display()
        )));
    }
    let media_json = (role == "audio")
        .then(|| {
            probe_media(path)
                .ok()
                .and_then(|media| serde_json::to_string(&media).ok())
        })
        .flatten();
    let audio_essence_hash = if role == "audio" && media_json.is_some() {
        decoded_audio_essence_hash(path).ok()
    } else {
        None
    };
    Ok(PreparedAsset {
        id: uuid::Uuid::new_v4().to_string(),
        path: path.to_path_buf(),
        role,
        verification_state: "verified",
        byte_size: Some(digests.byte_size()),
        blake3: Some(digests.blake3().to_string()),
        sha256: Some(digests.sha256().to_string()),
        mtime: Some(crate::timestamp::file_timestamp(after.modified()?)?),
        entry_identity: Some(file_identity(&after)),
        media_json,
        audio_essence_hash,
    })
}

fn find_or_insert_root(transaction: &Transaction<'_>, root: Option<&Path>) -> Result<String> {
    const LEGACY_ROOT: &str = "00000000-0000-0000-0000-000000000000";
    let Some(root) = root else {
        return Ok(LEGACY_ROOT.into());
    };
    let stored = path_to_storage(root)?;
    if let Some(id) = transaction
        .query_row(
            "SELECT id FROM library_roots WHERE path = ?1",
            [stored],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let now = crate::format_timestamp(Timestamp::now());
    let capabilities = RootCapabilities::detect(root)?;
    capabilities.require_safe_mutation()?;
    let capabilities_json = serde_json::to_string(&capabilities)?;
    transaction.execute(
        "INSERT INTO library_roots
         (id, path, state, capabilities_json, created_at, updated_at)
         VALUES (?1, ?2, 'online', ?3, ?4, ?4)",
        params![id, stored, capabilities_json, now],
    )?;
    Ok(id)
}

fn insert_asset(
    transaction: &Transaction<'_>,
    root_id: &str,
    root: Option<&Path>,
    asset: &PreparedAsset,
) -> Result<String> {
    let absolute_path = path_to_storage(&asset.path)?;
    if let Some(existing) = transaction
        .query_row(
            "SELECT id FROM assets WHERE absolute_path = ?1",
            [absolute_path],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Err(Error::Import(format!(
            "asset path is already registered as {existing}: {}",
            asset.path.display()
        )));
    }
    let relative = match root {
        Some(root) => asset.path.strip_prefix(root).map_err(|_error| {
            Error::Import(format!(
                "asset is outside its configured library root: {}",
                asset.path.display()
            ))
        })?,
        None => asset.path.as_path(),
    };
    let relative = path_to_storage(relative)?;
    let now = crate::format_timestamp(Timestamp::now());
    transaction.execute(
        "INSERT INTO assets
         (id, root_id, relative_path, absolute_path, role, managed,
          verification_state, byte_size, blake3, sha256, audio_essence_hash,
          mtime, entry_identity, media_json,
          first_seen_at, last_verified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6='verified', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
        params![
            asset.id,
            root_id,
            relative,
            absolute_path,
            asset.role,
            asset.verification_state,
            asset.byte_size,
            asset.blake3,
            asset.sha256,
            asset.audio_essence_hash,
            asset.mtime.map(crate::format_timestamp),
            asset.entry_identity,
            asset.media_json,
            now,
        ],
    )?;
    Ok(asset.id.clone())
}

fn find_or_reuse_asset(
    transaction: &Transaction<'_>,
    root_id: &str,
    root: Option<&Path>,
    asset: &PreparedAsset,
) -> Result<String> {
    let absolute_path = path_to_storage(&asset.path)?;
    let existing = transaction
        .query_row(
            "SELECT id, managed, verification_state, byte_size, blake3, sha256
             FROM assets WHERE absolute_path = ?1",
            [&absolute_path],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<u64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, managed, state, size, blake3, sha256)) = existing {
        if managed
            && state == "verified"
            && size == asset.byte_size
            && blake3 == asset.blake3
            && sha256 == asset.sha256
        {
            return Ok(id);
        }
        return Err(Error::Import(format!(
            "content-addressed asset path is not a verified identical managed asset: {}",
            asset.path.display()
        )));
    }
    insert_asset(transaction, root_id, root, asset)
}

fn store_artwork_metadata(
    transaction: &Transaction<'_>,
    asset_id: &str,
    original_asset_id: &str,
    release_id: &str,
    metadata: &ArtworkAssetMetadata,
) -> Result<()> {
    let release_group_id = transaction.query_row(
        "SELECT release_group_id FROM releases WHERE id = ?1",
        [release_id],
        |row| row.get::<_, Option<String>>(0),
    )?;
    let provenance = metadata.provenance();
    let (width, height) = metadata.dimensions();
    let exact_release_id = provenance.exact_release.then_some(release_id);
    let fallback_group = (!provenance.exact_release)
        .then_some(release_group_id)
        .flatten();
    let transform = (asset_id != original_asset_id).then(|| {
        serde_json::json!({
            "kind": "external-cover-projection",
            "source_asset_id": original_asset_id,
            "cropped": false,
            "upscaled": false,
            "generative": false
        })
        .to_string()
    });
    transaction.execute(
        "INSERT INTO artwork_metadata
         (asset_id, exact_release_id, release_group_id, potentially_inexact,
          role, source_provider, source_reference, provider_release_id,
          mime, width, height, approval_state, rights, original_asset_id, transform_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                 'approved', ?12, ?13, ?14)
         ON CONFLICT(asset_id) DO NOTHING",
        params![
            asset_id,
            exact_release_id,
            fallback_group,
            !provenance.exact_release,
            provenance.role.as_str(),
            provenance.source_provider,
            provenance.source_reference,
            provenance.provider_release_id,
            metadata.mime(),
            width,
            height,
            provenance.rights,
            original_asset_id,
            transform,
        ],
    )?;
    Ok(())
}

fn update_asset(
    transaction: &Transaction<'_>,
    asset_id: &str,
    asset: &PreparedAsset,
) -> Result<()> {
    let absolute_path = path_to_storage(&asset.path)?;
    let now = crate::format_timestamp(Timestamp::now());
    let changed = transaction.execute(
        "UPDATE assets
         SET role = ?2,
             managed = 1, verification_state = ?3, byte_size = ?4,
             blake3 = ?5, sha256 = ?6, audio_essence_hash = ?7,
             mtime = ?8, entry_identity = ?9, media_json = ?10,
             projection_state = 'current', last_verified_at = ?11
         WHERE absolute_path = ?1 AND id = ?12",
        params![
            absolute_path,
            asset.role,
            asset.verification_state,
            asset.byte_size,
            asset.blake3,
            asset.sha256,
            asset.audio_essence_hash,
            asset.mtime.map(crate::format_timestamp),
            asset.entry_identity,
            asset.media_json,
            now,
            asset_id,
        ],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Import(format!(
            "cannot verify missing asset record {asset_id}"
        )))
    }
}

fn split_external_id(external_id: Option<&ExternalId>) -> (Option<&str>, Option<&str>) {
    external_id.map_or((None, None), |id| {
        (Some(id.provider.as_str()), Some(id.value.as_str()))
    })
}

fn musicbrainz_id(external_id: Option<&ExternalId>) -> Option<&str> {
    external_id
        .filter(|id| id.provider == "musicbrainz")
        .map(|id| id.value.as_str())
}

fn path_to_storage(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        Error::Import(format!(
            "path is not valid UTF-8 and cannot be stored safely: {}",
            path.display()
        ))
    })
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let provider: Option<String> = row.get("metadata_provider")?;
    Ok(Item {
        id: row.get("id")?,
        album_id: row.get("album_id")?,
        path: PathBuf::from(row.get::<_, String>("path")?),
        title: row.get("title")?,
        artist: row.get("artist")?,
        album: row.get("album")?,
        albumartist: row.get("albumartist")?,
        genre: row.get("genre")?,
        year: row.get("year")?,
        track: row.get("track")?,
        disc: row.get("disc")?,
        format: AudioFormat::from_storage(&row.get::<_, String>("format")?),
        bitrate: row.get("bitrate")?,
        length: row.get("length")?,
        file_size: row.get("file_size")?,
        track_external_id: external_id(
            provider.as_deref(),
            row.get::<_, Option<String>>("external_track_id")?,
            "recording",
        ),
        release_external_id: external_id(
            provider.as_deref(),
            row.get::<_, Option<String>>("external_release_id")?,
            "release",
        ),
        added: parse_datetime(&row.get::<_, String>("added")?)?,
        mtime: parse_datetime(&row.get::<_, String>("mtime")?)?,
        singleton: row.get::<_, bool>("singleton")?,
        extended: crate::ExtendedMetadata::default(),
    })
}

fn row_to_album(row: &rusqlite::Row<'_>) -> rusqlite::Result<Album> {
    Ok(Album {
        id: row.get("id")?,
        album: row.get("album")?,
        albumartist: row.get("albumartist")?,
        year: row.get("year")?,
        artpath: row.get::<_, Option<String>>("artpath")?.map(PathBuf::from),
        external_id: external_id(
            row.get::<_, Option<String>>("metadata_provider")?
                .as_deref(),
            row.get::<_, Option<String>>("external_release_id")?,
            "release",
        ),
        added: parse_datetime(&row.get::<_, String>("added")?)?,
        extended: crate::ExtendedMetadata::default(),
    })
}

fn external_id(provider: Option<&str>, value: Option<String>, kind: &str) -> Option<ExternalId> {
    provider.zip(value).map(|(provider, value)| ExternalId {
        provider: provider.to_string(),
        kind: kind.to_owned(),
        value,
    })
}

fn parse_datetime(value: &str) -> rusqlite::Result<Timestamp> {
    value
        .parse::<Timestamp>()
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error)))
}

fn valid_datetime(value: &str) -> bool {
    value.parse::<Timestamp>().is_ok()
}

fn require_journal_row(changed: usize, action: &str) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Recovery(format!(
            "{action} expected one journal row, changed {changed}"
        )))
    }
}

fn unknown_retained_root(file: &JournalFile) -> Error {
    Error::Root(format!(
        "retained file has no verified root record: {}. Preserve it and review its operation journal",
        file.staged.display()
    ))
}

fn escape_like(value: &str) -> String {
    value
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_")
}

#[expect(
    clippy::too_many_lines,
    reason = "typed recovery keeps every operation/state/file-role branch visible in one exhaustive protocol"
)]
fn recover_operation(operation: &PendingOperation) -> Result<()> {
    let committed = match operation.state.as_str() {
        "db-committed" | "cleanup-pending" => true,
        "prepared" | "staging" | "finalizing" | "quarantining" | "publishing" | "failed" => false,
        _ => {
            return Err(Error::Recovery(
                "The journal does not identify the commit phase. Review the operation.".into(),
            ))
        }
    };
    if operation.files.iter().any(|file| {
        !matches!(
            file.state.as_str(),
            "prepared"
                | "acquired"
                | "staged"
                | "finalized"
                | "quarantined"
                | "published"
                | "already-missing"
                | "purged"
        )
    }) {
        return Err(Error::Recovery(
            "The journal contains an unknown file state. Review the operation.".into(),
        ));
    }
    for (ordinal, file) in operation.files.iter().enumerate() {
        match (operation.kind, committed) {
            (OperationKind::TagWrite, false) if file.role == "tag-rewrite" => {
                rollback_rewrite(operation, file, "tag-original")?;
            }
            (OperationKind::TagWrite, false) if file.role == "tag-original" => {
                restore_quarantined(file)?;
            }
            (OperationKind::TagWrite, true) if file.role == "tag-rewrite" => {
                finish_regular_publication(file)?;
            }
            (OperationKind::TagWrite, true) if file.role == "tag-original" => {
                if file.staged.exists() || file.staged.is_symlink() {
                    verify_source_identity(&file.staged, file)?;
                    verify_owned(&file.staged, file)?;
                }
            }
            (OperationKind::ArtworkWrite, false) if file.role == "artwork-rewrite" => {
                rollback_rewrite(operation, file, "artwork-original")?;
            }
            (OperationKind::ArtworkWrite, false) if file.role == "artwork-original" => {
                restore_quarantined(file)?;
            }
            (OperationKind::ArtworkWrite, true) if file.role == "artwork-rewrite" => {
                finish_regular_publication(file)?;
            }
            (OperationKind::ArtworkWrite, true) if file.role == "artwork-original" => {
                if file.staged.exists() || file.staged.is_symlink() {
                    verify_source_identity(&file.staged, file)?;
                    verify_owned(&file.staged, file)?;
                }
            }
            (OperationKind::RemoveDelete | OperationKind::PurgeDelete, false) => {
                restore_quarantined(file)?;
            }
            (OperationKind::RemoveDelete, true) => {
                if file.staged.exists() || file.staged.is_symlink() {
                    verify_source_identity(&file.staged, file)?;
                    verify_owned(&file.staged, file)?;
                }
            }
            (OperationKind::PurgeDelete, true) => {
                cleanup_purge_file(&operation.id, ordinal, file)?;
            }
            (
                OperationKind::ManifestWrite
                | OperationKind::RestoreCopy
                | OperationKind::AncillaryCopy,
                false,
            ) => rollback_regular_import(file)?,
            (OperationKind::PathWrite, committed) => {
                recover_path_projection(file, committed)?;
            }
            (OperationKind::ImportMove, true) if file.role == "track" => {
                verify_published_destination(file)?;
                cleanup_move_source(&operation.id, ordinal, file)?;
                remove_if_owned(&file.staged, file)?;
            }
            (OperationKind::ImportLink, true) if file.role == "track" => {
                let link = import_link_evidence(&file.destination, file)?;
                finish_regular_publication(&link)?;
            }
            (
                OperationKind::ImportCopy
                | OperationKind::ImportMove
                | OperationKind::ImportLink
                | OperationKind::ManifestWrite
                | OperationKind::RestoreCopy
                | OperationKind::AncillaryCopy,
                true,
            ) => {
                finish_regular_publication(file)?;
            }
            (OperationKind::ImportLink, false) if file.role == "track" => {
                rollback_link_import(file)?;
            }
            (
                OperationKind::ImportCopy | OperationKind::ImportMove | OperationKind::ImportLink,
                false,
            ) => {
                rollback_regular_import(file)?;
            }
            (OperationKind::ImportInPlace, _) => {
                return Err(Error::Recovery(format!(
                    "in-place import journal unexpectedly contains file role {:?}",
                    file.role
                )));
            }
            (OperationKind::TagWrite, _) => {
                return Err(Error::Recovery(format!(
                    "tag journal has unknown file role {:?}",
                    file.role
                )));
            }
            (OperationKind::ArtworkWrite, _) => {
                return Err(Error::Recovery(format!(
                    "artwork journal has unknown file role {:?}",
                    file.role
                )));
            }
        }
    }
    Ok(())
}

fn finish_regular_publication(file: &JournalFile) -> Result<()> {
    verify_published_destination(file)?;
    let acquired = owned_cleanup_path(&file.staged, file)?;
    cleanup_owned_path_with(
        &file.staged,
        &acquired,
        file,
        |_| Ok(()),
        || verify_published_destination(file),
    )
}

fn verify_published_destination(file: &JournalFile) -> Result<()> {
    let parent = file
        .destination
        .parent()
        .ok_or_else(|| Error::Recovery("The destination has no parent directory.".into()))?;
    verify_owned_anchored(&AnchoredRoot::open(parent)?, &file.destination, file)
}

fn cleanup_move_source(operation_id: &str, ordinal: usize, file: &JournalFile) -> Result<()> {
    let quarantine = move_cleanup_path(&file.source, operation_id, ordinal)?;
    let mut source = file.clone();
    source.owned_identity.clone_from(&file.source_identity);
    cleanup_owned_path_with(
        &file.source,
        &quarantine,
        &source,
        |_| Ok(()),
        || verify_published_destination(file),
    )
}

fn move_cleanup_path(source: &Path, operation_id: &str, ordinal: usize) -> Result<PathBuf> {
    let name = source.file_name().ok_or_else(|| {
        Error::Recovery(format!("move source has no filename: {}", source.display()))
    })?;
    let mut quarantine_name = std::ffi::OsString::from(".");
    quarantine_name.push(name);
    quarantine_name.push(format!(".rsbts-{operation_id}-{ordinal}.move"));
    Ok(crate::fsops::bounded_sibling_path(source, quarantine_name))
}

fn restore_quarantined(file: &JournalFile) -> Result<()> {
    if !file.staged.exists() && !file.staged.is_symlink() {
        return Ok(());
    }
    if file.source.exists() || file.source.is_symlink() {
        if same_entry(&file.source, &file.staged)? {
            verify_source_identity(&file.staged, file)?;
            verify_owned(&file.staged, file)?;
            remove_file_synced(&file.staged)?;
            return Ok(());
        }
        return Err(Error::Recovery(format!(
            "cannot restore {}; destination already exists",
            file.source.display()
        )));
    }
    verify_source_identity(&file.staged, file)?;
    verify_owned(&file.staged, file)?;
    rename_sibling_anchored(&file.staged, &file.source)?;
    Ok(())
}

fn remove_if_owned(path: &Path, file: &JournalFile) -> Result<()> {
    remove_if_owned_with(path, file, |_path| Ok(()))
}

fn remove_if_owned_with(
    path: &Path,
    file: &JournalFile,
    before_verification: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let acquired = owned_cleanup_path(path, file)?;
    cleanup_owned_path_with(path, &acquired, file, before_verification, || Ok(()))
}

fn owned_cleanup_path(path: &Path, file: &JournalFile) -> Result<PathBuf> {
    let evidence = serde_json::to_vec(&(path, &file.source, &file.staged, &file.destination))?;
    let token = blake3::hash(&evidence).to_hex();
    // Journal paths identify the same cleanup name after interruption.
    Ok(path.with_file_name(format!(".rsbts-{token}.recovery")))
}

fn cleanup_purge_file(operation_id: &str, ordinal: usize, file: &JournalFile) -> Result<()> {
    cleanup_purge_file_with(operation_id, ordinal, file, |_path| Ok(()))
}

fn cleanup_purge_file_with(
    operation_id: &str,
    ordinal: usize,
    file: &JournalFile,
    before_verification: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let acquired = purge_cleanup_path(operation_id, ordinal, &file.staged)?;
    cleanup_owned_path_with(
        &file.staged,
        &acquired,
        file,
        before_verification,
        || Ok(()),
    )
}

fn cleanup_owned_path_with(
    path: &Path,
    acquired: &Path,
    file: &JournalFile,
    before_verification: impl FnOnce(&Path) -> Result<()>,
    before_removal: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !journal_entry_exists(path)? && !journal_entry_exists(acquired)? {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::Recovery("journal recovery path has no anchored parent".into()))?;
    let root = match AnchoredRoot::open(parent) {
        Ok(root) => root,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let newly_acquired = if anchored_entry_exists(&root, acquired)? {
        if anchored_entry_exists(&root, path)? {
            return Err(Error::Recovery(format!(
                "journal recovery found both {} and {}; preserving both",
                path.display(),
                acquired.display()
            )));
        }
        false
    } else {
        if !anchored_entry_exists(&root, path)? {
            return Ok(());
        }
        root.rename_noreplace(path, acquired)?;
        true
    };
    before_verification(acquired)?;
    let verified = verify_owned_anchored(&root, acquired, file).and_then(|()| before_removal());
    if let Err(error) = verified {
        if newly_acquired {
            if let Err(restore) = root.rename_noreplace(acquired, path) {
                return Err(Error::Recovery(format!(
                    "{error}; acquired journal file remains at {}; safe restore failed: {restore}",
                    acquired.display()
                )));
            }
        }
        return Err(error);
    }
    if file.owned_identity.as_deref() != Some(&file_identity(&root.entry_metadata(acquired)?)) {
        return Err(Error::Recovery("The file changed before deletion.".into()));
    }
    root.remove_file(acquired)
}

pub(crate) fn journal_entry_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn purge_cleanup_path(operation_id: &str, ordinal: usize, staged: &Path) -> Result<PathBuf> {
    let operation = uuid::Uuid::parse_str(operation_id)
        .map_err(|error| Error::Recovery(format!("invalid purge operation ID: {error}")))?;
    // Durable journal fields produce the same acquisition name after interruption.
    Ok(staged.with_file_name(format!(".rsbts-{operation}-{ordinal}.purge-cleanup")))
}

fn anchored_entry_exists(root: &AnchoredRoot, path: &Path) -> Result<bool> {
    match root.entry_metadata(path) {
        Ok(_) => Ok(true),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn verify_owned_anchored(
    root: &AnchoredRoot,
    path: &Path,
    file: &JournalFile,
) -> Result<()> {
    let expected_identity = file.owned_identity.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no owned-file identity for {}; preserving it",
            path.display()
        ))
    })?;
    let expected_hash = file.content_hash.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no ownership hash for {}",
            path.display()
        ))
    })?;
    let before = root.entry_metadata(path)?;
    if file_identity(&before) != expected_identity
        || (!before.is_file() && !before.is_symlink())
        || before.file_type().is_symlink() != (file.role == "symlink")
    {
        return Err(Error::Recovery(format!(
            "refusing to touch replaced journal path {}",
            path.display()
        )));
    }
    let matches = if file.role == "symlink" {
        hash_os_string(&root.read_link(path)?) == expected_hash && file.sha256.is_none()
    } else {
        let digests = digest_reader(root.open_file(path)?)?;
        digests.blake3() == expected_hash
            && file
                .sha256
                .as_deref()
                .is_none_or(|hash| hash == digests.sha256())
    };
    if !matches || file_identity(&root.entry_metadata(path)?) != expected_identity {
        return Err(Error::Recovery(format!(
            "refusing to touch changed journal path {}",
            path.display()
        )));
    }
    Ok(())
}

fn remove_link_if_owned(path: &Path, file: &JournalFile) -> Result<()> {
    let Some(entry) = rollback_entry(path, file)? else {
        return Ok(());
    };
    let link = import_link_evidence(&entry, file)?;
    remove_if_owned(path, &link)
}

fn import_link_evidence(entry: &Path, file: &JournalFile) -> Result<JournalFile> {
    if !entry.is_symlink() || std::fs::read_link(entry)? != file.source {
        return Err(Error::Recovery(format!(
            "The import link changed at {}.",
            entry.display()
        )));
    }
    // Import digests describe the audio. Check the link itself before unlinking it.
    let digests = digest_file(&file.source)?;
    if file.content_hash.as_deref() != Some(digests.blake3())
        || file
            .sha256
            .as_deref()
            .is_some_and(|expected| expected != digests.sha256())
    {
        return Err(Error::Recovery(
            "The source of the import link changed.".into(),
        ));
    }
    let mut link = file.clone();
    link.role = "symlink".into();
    link.content_hash = Some(hash_os_string(&file.source));
    link.sha256 = None;
    Ok(link)
}

fn rollback_entry(path: &Path, file: &JournalFile) -> Result<Option<PathBuf>> {
    let acquired = owned_cleanup_path(path, file)?;
    if journal_entry_exists(&acquired)? {
        Ok(Some(acquired))
    } else {
        Ok(journal_entry_exists(path)?.then(|| path.to_path_buf()))
    }
}

// Check the captured original before discarding a completed rewrite. A concurrent
// editor can change the original between the first read and the no-clobber rename.
fn rollback_rewrite(operation: &PendingOperation, file: &JournalFile, role: &str) -> Result<()> {
    if let Some(original) = operation
        .files
        .iter()
        .find(|entry| entry.role == role && entry.source == file.destination)
    {
        let retained = journal_entry_exists(&original.staged)?;
        let staged = rollback_entry(&file.staged, file)?;
        if !retained && staged.is_none() && file.content_hash.is_some() {
            // A reviewer can move the conflicting rewrite aside. Never remove the
            // remaining file when no original is available for restoration.
            let metadata = std::fs::symlink_metadata(&original.source)?;
            if file.owned_identity.as_deref() == Some(file_identity(&metadata).as_str())
                || journal_entry_exists(&owned_cleanup_path(&file.destination, file)?)?
            {
                return Err(Error::Recovery(
                    "The original is missing. Preserve the rewrite for review.".into(),
                ));
            }
            return Ok(());
        }
        if retained || (file.content_hash.is_some() && staged.is_some()) {
            let path = if retained {
                &original.staged
            } else {
                &original.source
            };
            verify_owned(path, original).map_err(|error| {
                Error::Recovery(format!(
                    "The original changed at {}. Preserve both versions and review {} before recovery. {error}",
                    path.display(), file.staged.display()
                ))
            })?;
        }
    }
    rollback_regular_import(file)
}

fn rollback_regular_import(file: &JournalFile) -> Result<()> {
    rollback_import_paths(file, remove_if_owned)
}

fn rollback_link_import(file: &JournalFile) -> Result<()> {
    rollback_import_paths(file, remove_link_if_owned)
}

fn recover_path_projection(file: &JournalFile, committed: bool) -> Result<()> {
    if committed {
        return finish_regular_publication(file);
    }
    let source_exists = file.source.exists() || file.source.is_symlink();
    let staged_exists = file.staged.exists() || file.staged.is_symlink();
    let destination_exists = file.destination.exists() || file.destination.is_symlink();
    if source_exists {
        if staged_exists || destination_exists {
            return Err(Error::Recovery(format!(
                "path-projection source is occupied; preserving every candidate for review: {}",
                file.source.display()
            )));
        }
        return Ok(());
    }
    let retained = if staged_exists {
        &file.staged
    } else if destination_exists {
        &file.destination
    } else {
        return Err(Error::Recovery(format!(
            "path projection lost every expected candidate for {}",
            file.source.display()
        )));
    };
    verify_owned(retained, file)?;
    let anchor = common_path_ancestor(retained, &file.source)?;
    AnchoredRoot::open(&anchor)?.rename_noreplace(retained, &file.source)
}

fn common_path_ancestor(left: &Path, right: &Path) -> Result<PathBuf> {
    let mut ancestor = left
        .parent()
        .ok_or_else(|| Error::Recovery(format!("path has no parent: {}", left.display())))?;
    while !right.starts_with(ancestor) {
        ancestor = ancestor.parent().ok_or_else(|| {
            Error::Recovery(format!(
                "paths do not share an absolute recovery root: {} and {}",
                left.display(),
                right.display()
            ))
        })?;
    }
    Ok(ancestor.to_path_buf())
}

fn rollback_import_paths(
    file: &JournalFile,
    remove_owned: fn(&Path, &JournalFile) -> Result<()>,
) -> Result<()> {
    if file.state == "prepared" {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if file.owned_identity.is_none()
            && file
                .staged
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().len() > 255)
        {
            // Older versions could journal a sibling name that the filesystem cannot create.
            // Check the leaf relative to an open parent, so a long full path is not mistaken for absence.
            let parent = file
                .staged
                .parent()
                .ok_or_else(|| Error::Recovery("prepared import stage has no parent".into()))?;
            let root = match AnchoredRoot::open(parent) {
                Ok(root) => root,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let impossible_name = matches!(
                root.entry_metadata(&file.staged),
                Err(Error::Io(error))
                    if error.raw_os_error() == Some(rustix::io::Errno::NAMETOOLONG.raw_os_error())
            );
            if impossible_name
                && !anchored_entry_exists(&root, &owned_cleanup_path(&file.staged, file)?)?
            {
                return Ok(());
            }
        }
        return remove_owned(&file.staged, file);
    }
    if file.state == "acquired" {
        return remove_if_entry_owned(&file.staged, file);
    }
    let staged = rollback_entry(&file.staged, file)?;
    let destination = rollback_entry(&file.destination, file)?;
    let collision = match (&staged, &destination) {
        (Some(staged), Some(destination)) => !same_entry(staged, destination)?,
        _ => false,
    };
    if collision {
        // A no-clobber finalization failed because another file won the destination.
        return remove_owned(&file.staged, file);
    }
    if destination.is_some() {
        remove_owned(&file.destination, file)?;
    }
    if staged.is_some() {
        remove_owned(&file.staged, file)?;
    }
    Ok(())
}

fn remove_if_entry_owned(path: &Path, file: &JournalFile) -> Result<()> {
    if !path.exists() && !path.is_symlink() {
        return Ok(());
    }
    let expected = file.owned_identity.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no acquired identity for {}; preserving it",
            path.display()
        ))
    })?;
    let metadata = std::fs::symlink_metadata(path)?;
    if file_object_identity(&metadata) != expected {
        return Err(Error::Recovery(format!(
            "acquired journal path was replaced; preserving {}",
            path.display()
        )));
    }
    remove_file_synced(path)
}

#[cfg(unix)]
fn same_entry(left: &Path, right: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let left = std::fs::symlink_metadata(left)?;
    let right = std::fs::symlink_metadata(right)?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(not(unix))]
fn same_entry(left: &Path, right: &Path) -> Result<bool> {
    let left = std::fs::canonicalize(left)?;
    let right = std::fs::canonicalize(right)?;
    Ok(left == right)
}

fn verify_owned(path: &Path, file: &JournalFile) -> Result<()> {
    let expected_identity = file.owned_identity.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no owned-file identity for {}; preserving it",
            path.display()
        ))
    })?;
    let before = std::fs::symlink_metadata(path)?;
    if file_identity(&before) != expected_identity {
        return Err(Error::Recovery(format!(
            "refusing to touch replaced journal path {}",
            path.display()
        )));
    }
    verify_content_hash(path, file)?;
    let after = std::fs::symlink_metadata(path)?;
    if file_identity(&after) == expected_identity {
        Ok(())
    } else {
        Err(Error::Recovery(format!(
            "journal path changed while it was being verified: {}",
            path.display()
        )))
    }
}

fn verify_content_hash(path: &Path, file: &JournalFile) -> Result<()> {
    let expected = file.content_hash.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no ownership hash for {}",
            path.display()
        ))
    })?;
    let actual = journal_hash_path(path, &file.role)?;
    if actual != expected {
        return Err(Error::Recovery(format!(
            "refusing to touch changed journal path {}",
            path.display()
        )));
    }
    if let Some(expected_sha256) = &file.sha256 {
        if path.is_symlink() || digest_file(path)?.sha256() != expected_sha256 {
            return Err(Error::Recovery(format!(
                "refusing to touch journal path with changed SHA-256: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn verify_source_identity(path: &Path, file: &JournalFile) -> Result<()> {
    let expected = file.source_identity.as_deref().ok_or_else(|| {
        Error::Recovery(format!(
            "journal has no source identity for {}; preserving it",
            path.display()
        ))
    })?;
    let metadata = if file.role == "symlink" {
        std::fs::symlink_metadata(path)?
    } else {
        std::fs::metadata(path)?
    };
    if file_identity(&metadata) == expected {
        Ok(())
    } else {
        Err(Error::Recovery(format!(
            "refusing to remove replaced move source {}",
            path.display()
        )))
    }
}

pub(crate) fn hash_path(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher.finalize().to_hex().to_string())
}

pub(crate) fn journal_hash_path(path: &Path, role: &str) -> Result<String> {
    if role == "symlink" {
        let target = std::fs::read_link(path)?;
        Ok(hash_os_string(&target))
    } else {
        hash_path(path)
    }
}

#[cfg(unix)]
pub(crate) fn file_identity(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;

    format!(
        "{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        metadata.mtime(),
        metadata.mtime_nsec()
    )
}

#[cfg(unix)]
pub(crate) fn file_object_identity(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;

    format!("{}:{}", metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
pub(crate) fn file_identity(metadata: &std::fs::Metadata) -> String {
    format!("{}:{:?}", metadata.len(), metadata.modified().ok())
}

#[cfg(not(unix))]
pub(crate) fn file_object_identity(metadata: &std::fs::Metadata) -> String {
    format!("{:?}", metadata.created().ok())
}

pub(crate) fn remove_file_synced(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        Error::Recovery(format!(
            "filesystem entry has no anchored parent: {}",
            path.display()
        ))
    })?;
    AnchoredRoot::open(parent)?.remove_file(path)
}

fn rename_sibling_anchored(source: &Path, destination: &Path) -> Result<()> {
    let parent = source.parent().ok_or_else(|| {
        Error::Recovery(format!(
            "filesystem entry has no anchored parent: {}",
            source.display()
        ))
    })?;
    if destination.parent() != Some(parent) {
        return Err(Error::Recovery(format!(
            "safe recovery rename must remain in one directory: {} -> {}",
            source.display(),
            destination.display()
        )));
    }
    AnchoredRoot::open(parent)?.rename_noreplace(source, destination)
}

#[cfg(unix)]
fn hash_os_string(value: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    blake3::hash(value.as_os_str().as_bytes())
        .to_hex()
        .to_string()
}

#[cfg(not(unix))]
fn hash_os_string(value: &Path) -> String {
    blake3::hash(value.to_string_lossy().as_bytes())
        .to_hex()
        .to_string()
}

#[cfg(test)]
mod tests {
    use crate::sql_trace::{start_trace, stop_trace};

    use super::*;

    fn recovery_plan_fixture(
        kind: OperationKind,
        state: &str,
        total: Option<u64>,
    ) -> Result<(Library, PlanId, String)> {
        let library = Library::open_in_memory()?;
        let plan_kind = if kind == OperationKind::PurgeDelete {
            crate::operations::PlanKind::Purge
        } else {
            crate::operations::PlanKind::TagProjection
        };
        let plan = library.create_durable_plan(
            plan_kind,
            &serde_json::json!({}),
            &serde_json::json!({}),
            total,
        )?;
        library.approve_durable_plan(&plan)?;
        library.start_durable_plan(&plan)?;
        library.update_plan_progress(&plan, 2, None)?;
        let operation = library.create_operation_for_plan(kind, &[], Some(plan.as_str()), None)?;
        library.set_operation_state(&operation, state, None)?;
        Ok((library, plan, operation))
    }

    #[test]
    fn recovery_finishes_rollback_plans_once() -> Result<()> {
        let (mut library, plan, operation) =
            recovery_plan_fixture(OperationKind::TagWrite, "prepared", Some(3))?;
        let events = library.plan_events(&plan)?.len();
        let report = library.recover_pending()?;
        assert_eq!(report.recovered_operations, [operation]);
        assert_eq!(
            library.durable_plan(&plan)?.state(),
            crate::operations::PlanState::Failed
        );
        assert_eq!(library.plan_events(&plan)?.len(), events + 1);
        assert_eq!(
            library.recover_pending()?.recovered_operations,
            [] as [std::string::String; 0]
        );
        assert_eq!(library.plan_events(&plan)?.len(), events + 1);
        Ok(())
    }

    #[test]
    fn recovery_finishes_committed_plans_and_progress() -> Result<()> {
        for state in ["db-committed", "cleanup-pending"] {
            for total in [Some(3), None] {
                let (mut library, plan, operation) =
                    recovery_plan_fixture(OperationKind::TagWrite, state, total)?;
                let events = library.plan_events(&plan)?.len();
                assert_eq!(library.recover_pending()?.recovered_operations, [operation]);
                let durable = library.durable_plan(&plan)?;
                assert_eq!(durable.state(), crate::operations::PlanState::Complete);
                assert_eq!(durable.progress(), (total.unwrap_or(2), total));
                assert_eq!(library.plan_events(&plan)?.len(), events + 1);
                assert_eq!(
                    library.recover_pending()?.recovered_operations,
                    [] as [std::string::String; 0]
                );
                assert_eq!(library.plan_events(&plan)?.len(), events + 1);
            }
        }
        Ok(())
    }

    #[test]
    fn recovery_preserves_terminal_plans_and_events() -> Result<()> {
        use crate::operations::PlanState;
        for outcome in [PlanState::Complete, PlanState::Failed, PlanState::Cancelled] {
            for state in ["prepared", "db-committed"] {
                let (mut library, plan, operation) =
                    recovery_plan_fixture(OperationKind::PurgeDelete, state, Some(3))?;
                library.finish_durable_plan(&plan, outcome, Some("original terminal result"))?;
                let before = serde_json::to_value(library.durable_plan(&plan)?)?;
                let events = serde_json::to_value(library.plan_events(&plan)?)?;
                assert_eq!(library.recover_pending()?.recovered_operations, [operation]);
                assert_eq!(
                    library.recover_pending()?.recovered_operations,
                    [] as [std::string::String; 0]
                );
                assert_eq!(serde_json::to_value(library.durable_plan(&plan)?)?, before);
                assert_eq!(serde_json::to_value(library.plan_events(&plan)?)?, events);
            }
        }
        Ok(())
    }

    #[test]
    fn recovery_completion_rolls_back_plan_and_history_on_journal_error() -> Result<()> {
        use crate::operations::PlanState;
        for state in ["prepared", "db-committed"] {
            let temporary = tempfile::tempdir()?;
            let (mut library, plan, operation) =
                recovery_plan_fixture(OperationKind::PurgeDelete, state, Some(3))?;
            let original = JournalFile {
                source: temporary.path().join("source"),
                staged: temporary.path().join("retained"),
                destination: temporary.path().join("source"),
                content_hash: None,
                sha256: None,
                source_identity: None,
                owned_identity: None,
                role: "track".into(),
                state: "quarantined".into(),
            };
            let origin = library
                .create_operation(OperationKind::RemoveDelete, std::slice::from_ref(&original))?;
            library.set_file_state(&origin, 0, "quarantined")?;
            library.complete_operation(&origin)?;
            let purge = JournalFile {
                source: original.staged.clone(),
                staged: temporary.path().join("purge"),
                destination: original.staged,
                role: "purge-retained-file".into(),
                ..original
            };
            library.append_operation_file(&operation, &purge)?;
            let events = library.plan_events(&plan)?.len();
            library.conn.execute_batch(
                "CREATE TEMP TRIGGER reject_recovery_completion
                 BEFORE UPDATE OF state ON operation_journal WHEN NEW.state = 'complete'
                 BEGIN SELECT RAISE(ABORT, 'journal completion blocked'); END;",
            )?;
            assert!(library.recover_pending().is_err());
            assert_eq!(
                library.durable_plan(&plan)?.state(),
                PlanState::Running,
                "journal failure committed a terminal plan separately"
            );
            assert_eq!(library.plan_events(&plan)?.len(), events);
            let retained_state: String = library.conn.query_row(
                "SELECT state FROM operation_files WHERE operation_id = ?1",
                [&origin],
                |row| row.get(0),
            )?;
            assert_eq!(retained_state, "quarantined");
            assert_eq!(library.pending_operations()?.len(), 1);
            library
                .conn
                .execute_batch("DROP TRIGGER reject_recovery_completion")?;
            assert_eq!(library.recover_pending()?.recovered_operations, [operation]);
            let expected = if state == "db-committed" {
                PlanState::Complete
            } else {
                PlanState::Failed
            };
            assert_eq!(library.durable_plan(&plan)?.state(), expected);
            assert_eq!(library.plan_events(&plan)?.len(), events + 1);
            assert_eq!(
                library.recover_pending()?.recovered_operations,
                [] as [std::string::String; 0]
            );
            assert_eq!(library.plan_events(&plan)?.len(), events + 1);
        }
        Ok(())
    }

    #[test]
    fn regexp_reuses_a_bound_pattern_within_one_statement() -> Result<()> {
        let library = Library::open_in_memory()?;
        REGEXP_COMPILATIONS.with(|count| count.set(0));
        let matched: usize = library.conn.query_row(
            "WITH RECURSIVE inputs(id) AS (
                 SELECT 1 UNION ALL SELECT id + 1 FROM inputs WHERE id < 1000
             )
             SELECT COUNT(*) FROM inputs WHERE CAST(id AS TEXT) REGEXP ?1",
            ["^[0-9]+$"],
            |row| row.get(0),
        )?;
        assert_eq!(matched, 1_000);
        assert_eq!(
            REGEXP_COMPILATIONS.with(std::cell::Cell::get),
            1,
            "the controlled statement recompiled its unchanged bound pattern"
        );
        Ok(())
    }

    #[test]
    fn regexp_cache_follows_pattern_bindings_and_row_values() -> Result<()> {
        let library = Library::open_in_memory()?;
        let mut statement = library.conn.prepare("SELECT regexp(?1, ?2)")?;
        for (pattern, value, expected) in
            [("^a$", "a", true), ("^b$", "a", false), ("^b$", "b", true)]
        {
            let actual: bool = statement.query_row([pattern, value], |row| row.get(0))?;
            assert_eq!(actual, expected, "stale regexp binding: {pattern}, {value}");
        }
        let mut row_patterns = library.conn.prepare(
            "WITH patterns(pattern) AS (VALUES ('^a$'), ('^b$'), ('a+'))
             SELECT regexp(pattern, 'a') FROM patterns",
        )?;
        let actual = row_patterns
            .query_map([], |row| row.get::<_, bool>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            actual,
            [true, false, true],
            "regexp reused another row's pattern"
        );
        Ok(())
    }

    #[test]
    fn regexp_preserves_null_and_malformed_pattern_behavior() -> Result<()> {
        let library = Library::open_in_memory()?;
        let null_match: bool = library
            .conn
            .query_row("SELECT regexp('a', NULL)", [], |row| row.get(0))?;
        assert!(!null_match);
        for sql in [
            "SELECT regexp('[', 'a')",
            "SELECT regexp('[', NULL)",
            "SELECT regexp(NULL, 'a')",
        ] {
            assert!(
                library
                    .conn
                    .query_row(sql, [], |row| row.get::<_, bool>(0))
                    .is_err(),
                "regexp hid a pattern error: {sql}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_small_exact_query_has_a_bounded_statement_count() -> Result<()> {
        let mut library = Library::open_in_memory()?;
        library.conn.execute_batch(
            "WITH RECURSIVE records(id) AS (
                 SELECT 1 UNION ALL SELECT id + 1 FROM records WHERE id < 10
             )
             INSERT INTO items
                 (path, title, artist, album, format, bitrate, length, added, mtime)
             SELECT printf('/missing/%d.flac', id),
                    CASE id WHEN 7 THEN 'Target' ELSE printf('Other %d', id) END,
                    'Artist', 'Album', 'FLAC', 1, 1.0,
                    '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z'
             FROM records;",
        )?;
        start_trace(&mut library.conn)?;
        let items = library.query_items(&Query::parse("title:=Target")?)?;
        let statements = stop_trace(&mut library.conn)?;

        assert_eq!(items.len(), 1);
        assert!(
            statements.len() <= 4,
            "small exact query executed {} statements: {statements:#?}",
            statements.len()
        );
        assert!(statements
            .iter()
            .all(|statement| !statement.to_ascii_lowercase().contains("integrity_check")));
        Ok(())
    }

    #[test]
    fn purge_selection_does_not_rescan_history_for_each_file() -> Result<()> {
        const FILES: i32 = 2_000;
        let mut library = Library::open_in_memory()?;
        library.conn.execute_batch(
            "INSERT INTO operation_journal
                 (id, kind, state, created_at, updated_at, completed_at)
             VALUES ('retained-fixture', 'remove-delete', 'complete',
                     '2020-01-01', '2020-01-01', '2020-01-01'),
                    ('active-purge', 'purge-delete', 'quarantining',
                     '2020-01-01', '2020-01-01', NULL),
                    ('rolled-back-purge', 'purge-delete', 'complete',
                     '2020-01-01', '2020-01-01', '2020-01-01');
             INSERT INTO operation_files
                 (operation_id, ordinal, source_path, staged_path, destination_path, state)
             VALUES ('active-purge', 0, '/generated/retained-1',
                     '/generated/active-purge', '/generated/retained-1', 'prepared'),
                    ('rolled-back-purge', 0, '/generated/retained-2',
                     '/generated/rolled-back-purge', '/generated/retained-2', 'restored');",
        )?;
        library.conn.execute(
            "WITH RECURSIVE records(id) AS (
                 SELECT 1 UNION ALL SELECT id + 1 FROM records WHERE id < ?1
             )
             INSERT INTO operation_files
                 (operation_id, ordinal, source_path, staged_path, destination_path, state)
             SELECT 'retained-fixture', id, '/generated/source-' || id,
                    '/generated/retained-' || id, '/generated/source-' || id,
                    'quarantined' FROM records",
            [FILES],
        )?;
        start_trace(&mut library.conn)?;
        let selected = library.retained_removals_before(Timestamp::now())?;
        let statements = stop_trace(&mut library.conn)?;
        assert_eq!(selected.len(), 1_999);
        assert_eq!(selected[0].ordinal, 2);

        assert_eq!(statements.len(), 1);
        let mut measured = library.conn.prepare(&statements[0])?;
        let count = measured
            .query_map([], |_row| Ok(()))?
            .try_fold(0, |count, row| row.map(|()| count + 1))?;
        assert_eq!(count, FILES - 1);
        let steps = measured.get_status(rusqlite::StatementStatus::VmStep);
        assert!(
            steps < FILES * 100,
            "purge selection rescanned retained history: {steps} VM steps for {FILES} files"
        );
        Ok(())
    }

    #[test]
    fn current_schema_dry_run_uses_a_read_only_connection_without_copying() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        drop(Library::open(&database)?);

        let snapshot = Library::open_snapshot(&database)?;
        assert_eq!(snapshot.path(), Some(database.as_path()));
        assert!(snapshot
            .create_operation(OperationKind::ImportCopy, &[])
            .is_err());
        Ok(())
    }

    #[test]
    fn missing_database_snapshots_reject_mutation() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("missing.db");
        let snapshot = Library::open_snapshot(&database)?;
        let result = snapshot.create_durable_plan(
            crate::operations::PlanKind::Removal,
            &serde_json::json!({}),
            &serde_json::json!({}),
            None,
        );

        assert!(
            result.is_err(),
            "missing-database snapshot accepted a durable write: {result:?}"
        );
        assert!(snapshot.query_items(&Query::all())?.is_empty());
        assert_eq!(snapshot.stats()?.tracks, 0);
        assert!(!database.exists());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn migrated_snapshot_recovery_preserves_journaled_files() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("legacy.db");
        let staged = temporary.path().join("owned.stage");
        let destination = temporary.path().join("destination.flac");
        std::fs::write(&staged, b"owned audio")?;
        let source = Connection::open(&database)?;
        for migration in migrations::MIGRATIONS
            .iter()
            .filter(|migration| migration.version < migrations::LATEST_VERSION)
        {
            source.execute_batch(migration.sql)?;
        }
        source.execute(
            "INSERT INTO operation_journal (id, kind, state, created_at, updated_at)
             VALUES ('snapshot-import', 'import-copy', 'staging', ?1, ?1)",
            [crate::format_timestamp(Timestamp::now())],
        )?;
        source.execute(
            "INSERT INTO operation_files
                 (operation_id, ordinal, source_path, staged_path, destination_path,
                  content_hash, owned_identity, role, state)
             VALUES ('snapshot-import', 0, ?1, ?2, ?3, ?4, ?5, 'track', 'staged')",
            params![
                path_to_storage(&temporary.path().join("source.flac"))?,
                path_to_storage(&staged)?,
                path_to_storage(&destination)?,
                hash_path(&staged)?,
                file_identity(&std::fs::metadata(&staged)?),
            ],
        )?;
        drop(source);
        let before = std::fs::read(&database)?;
        let mut snapshot = Library::open_snapshot(&database)?;
        assert_eq!(
            snapshot.migration_report().from_version,
            migrations::LATEST_VERSION - 1
        );

        let result = snapshot.recover_pending();

        assert_eq!(
            std::fs::read(&staged).ok().as_deref(),
            Some(b"owned audio".as_slice()),
            "migrated snapshot recovery changed a journaled file: {result:?}"
        );
        assert!(result.is_err(), "snapshot accepted recovery: {result:?}");
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&database)?, before);
        assert!(snapshot.query_items(&Query::all())?.is_empty());
        Ok(())
    }

    #[test]
    fn a_second_library_writer_is_rejected_before_database_work() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        let first = Library::open(&database)?;
        assert!(Library::open(&database).is_err());
        assert!(first.query_items(&Query::all())?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_database_symbolic_link_cannot_bypass_the_writer_lease() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        let alias = temporary.path().join("alias.db");
        let first = Library::open(&database)?;
        std::os::unix::fs::symlink(&database, &alias)?;
        let before = std::fs::read(&database)?;

        assert!(
            Library::open(&alias).is_err(),
            "a database symbolic link admitted a second writer"
        );
        assert_eq!(std::fs::read(&database)?, before);
        assert!(first.query_items(&Query::all())?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_database_hard_link_cannot_bypass_the_writer_lease() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        let alias = temporary.path().join("alias.db");
        let first = Library::open(&database)?;
        std::fs::hard_link(&database, &alias)?;
        let before = std::fs::read(&database)?;

        assert!(
            Library::open(&alias).is_err(),
            "a database hard link admitted a second writer"
        );
        assert_eq!(std::fs::read(&database)?, before);
        assert!(first.query_items(&Query::all())?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_new_database_opens_through_a_parent_symbolic_link() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let parent = temporary.path().join("catalog");
        let alias_parent = temporary.path().join("catalog-alias");
        std::fs::create_dir(&parent)?;
        std::os::unix::fs::symlink(&parent, &alias_parent)?;
        let database = parent.join("library.db");
        let alias = alias_parent.join("library.db");

        let result = Library::open(&alias);
        assert!(
            result.is_ok(),
            "a new database could not use its canonical parent"
        );
        let first = result?;
        assert!(database.is_file());
        let before = std::fs::read(&database)?;
        assert!(Library::open(&database).is_err());
        assert_eq!(std::fs::read(&database)?, before);
        assert!(first.query_items(&Query::all())?.is_empty());
        drop(first);
        let second = Library::open(&database)?;
        assert!(Library::open(&alias).is_err());
        assert!(second.query_items(&Query::all())?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_writer_reports_the_requested_database_path() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        let alias = temporary.path().join("alias.db");
        drop(Library::open(&database)?);
        std::os::unix::fs::symlink(&database, &alias)?;

        let library = Library::open(&alias)?;
        assert_eq!(library.path(), Some(alias.as_path()));
        Ok(())
    }

    #[test]
    fn audit_preserves_and_reports_missing_files() -> Result<()> {
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::ImportCopy, &[])?;
        let album = Album {
            id: None,
            album: "Missing".into(),
            albumartist: "Nobody".into(),
            year: None,
            artpath: None,
            external_id: None,
            added: Timestamp::now(),
            extended: crate::ExtendedMetadata::default(),
        };
        let item = Item {
            id: None,
            album_id: None,
            path: PathBuf::from("/definitely/missing.flac"),
            title: "Missing".into(),
            artist: "Nobody".into(),
            album: "Missing".into(),
            albumartist: None,
            genre: None,
            year: None,
            track: Some(1),
            disc: Some(1),
            format: AudioFormat::Flac,
            bitrate: 0,
            length: 1.0,
            file_size: None,
            track_external_id: None,
            release_external_id: None,
            added: Timestamp::now(),
            mtime: Timestamp::now(),
            singleton: false,
            extended: crate::ExtendedMetadata::default(),
        };
        library.commit_import(&operation, Some(&album), &[item])?;
        library.complete_operation(&operation)?;
        let audit = library.audit()?;
        assert!(matches!(
            audit.issues.first(),
            Some(AuditIssue::MissingFile { .. })
        ));
        Ok(())
    }

    #[test]
    fn quick_and_deep_audit_detect_external_asset_changes() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("track.flac");
        std::fs::write(&path, b"original audio")?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::ImportCopy, &[])?;
        let album = Album {
            id: None,
            album: "Album".into(),
            albumartist: "Artist".into(),
            year: None,
            artpath: None,
            external_id: None,
            added: Timestamp::now(),
            extended: crate::ExtendedMetadata::default(),
        };
        let item = Item {
            id: None,
            album_id: None,
            path: path.clone(),
            title: "Track".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            albumartist: None,
            genre: None,
            year: None,
            track: Some(1),
            disc: Some(1),
            format: AudioFormat::Flac,
            bitrate: 1,
            length: 1.0,
            file_size: Some(14),
            track_external_id: None,
            release_external_id: None,
            added: Timestamp::now(),
            mtime: Timestamp::now(),
            singleton: false,
            extended: crate::ExtendedMetadata::default(),
        };
        library.commit_import(&operation, Some(&album), &[item])?;
        library.complete_operation(&operation)?;

        std::fs::write(&path, b"changed")?;
        let quick = library.audit_with_mode(AuditMode::Quick)?;
        assert!(quick.issues.iter().any(|issue| matches!(
            issue,
            AuditIssue::AssetSizeMismatch { path: changed, .. } if changed == &path
        )));

        assert!(matches!(
            library.audit_with_mode(AuditMode::Deep),
            Err(Error::Operation(detail))
                if detail.contains("durable, paged fixity workflow")
        ));
        Ok(())
    }

    #[test]
    fn completed_operations_remain_as_durable_history() -> Result<()> {
        let library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::ImportCopy, &[])?;
        library.complete_operation(&operation)?;
        let (state, completed_at): (String, Option<String>) = library.conn.query_row(
            "SELECT state, completed_at FROM operation_journal WHERE id = ?1",
            [&operation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(state, "complete");
        assert!(completed_at.is_some());
        assert!(library.pending_operations()?.is_empty());
        Ok(())
    }

    #[test]
    fn current_databases_preserve_unknown_sizes_for_explicit_audit() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let database_path = temporary.path().join("library.db");
        let track_path = temporary.path().join("track.flac");
        std::fs::write(&track_path, b"audio")?;
        {
            let library = Library::open(&database_path)?;
            library.conn.execute(
                "INSERT INTO albums (album, albumartist, added)
                 VALUES ('Album', 'Artist', '2024-01-01T00:00:00Z')",
                [],
            )?;
            let album_id = library.conn.last_insert_rowid();
            library.conn.execute(
                "INSERT INTO items
                 (album_id, path, title, artist, album, format, bitrate, length, added, mtime)
                 VALUES (?1, ?2, 'Track', 'Artist', 'Album', 'FLAC', 1, 1,
                         '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z')",
                params![album_id, path_to_storage(&track_path)?],
            )?;
        }

        let library = Library::open(&database_path)?;
        assert!(library.audit()?.issues.iter().any(|issue| matches!(
            issue,
            AuditIssue::UnknownFileSize { path, .. } if path == &track_path
        )));
        Ok(())
    }

    #[test]
    fn audit_detects_external_content_search_index_drift() -> Result<()> {
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::ImportCopy, &[])?;
        let album = Album {
            id: None,
            album: "Indexed".into(),
            albumartist: "Artist".into(),
            year: None,
            artpath: None,
            external_id: None,
            added: Timestamp::now(),
            extended: crate::ExtendedMetadata::default(),
        };
        let item = Item {
            id: None,
            album_id: None,
            path: PathBuf::from("/definitely/missing-indexed.flac"),
            title: "Indexed".into(),
            artist: "Artist".into(),
            album: "Indexed".into(),
            albumartist: None,
            genre: None,
            year: None,
            track: Some(1),
            disc: Some(1),
            format: AudioFormat::Flac,
            bitrate: 0,
            length: 1.0,
            file_size: Some(1),
            track_external_id: None,
            release_external_id: None,
            added: Timestamp::now(),
            mtime: Timestamp::now(),
            singleton: false,
            extended: crate::ExtendedMetadata::default(),
        };
        library.commit_import(&operation, Some(&album), &[item])?;
        library.complete_operation(&operation)?;
        library.conn.execute(
            "INSERT INTO items_fts(items_fts, rowid, title, artist, album, albumartist, genre)
             SELECT 'delete', id, title, artist, album, albumartist, genre FROM items",
            [],
        )?;

        let audit = library.audit()?;
        assert!(audit
            .issues
            .iter()
            .any(|issue| matches!(issue, AuditIssue::SearchIndexInconsistent { .. })));
        Ok(())
    }

    #[test]
    fn parameterized_query_handles_quotes() -> Result<()> {
        let library = Library::open_in_memory()?;
        let query = Query::parse("artist:o'brien")?;
        assert!(library.query_items(&query)?.is_empty());
        Ok(())
    }

    #[test]
    fn full_text_quotes_are_literal_and_empty_stats_are_valid() -> Result<()> {
        let library = Library::open_in_memory()?;
        assert!(library.query_items(&Query::parse("o'brien")?)?.is_empty());
        assert!(library.query_items(&Query::parse("C++")?)?.is_empty());
        let stats = library.stats()?;
        assert_eq!(stats.tracks, 0);
        assert_eq!(stats.unknown_sizes, 0);
        Ok(())
    }

    #[test]
    fn cached_statistics_follow_insert_update_and_delete() -> Result<()> {
        let library = Library::open_in_memory()?;
        library.conn.execute(
            "INSERT INTO albums (album, albumartist, added)
             VALUES ('First', 'Artist A', '2026-01-01T00:00:00Z'),
                    ('Second', 'Artist B', '2026-01-01T00:00:00Z')",
            [],
        )?;
        let first_album: i64 =
            library
                .conn
                .query_row("SELECT id FROM albums WHERE album = 'First'", [], |row| {
                    row.get(0)
                })?;
        let second_album: i64 =
            library
                .conn
                .query_row("SELECT id FROM albums WHERE album = 'Second'", [], |row| {
                    row.get(0)
                })?;
        library.conn.execute(
            "INSERT INTO items
             (album_id, path, title, artist, album, format, bitrate, length,
              added, mtime, file_size)
             VALUES (?1, '/one.wav', 'One', 'Artist A', 'First', 'WAV', 0, 2.0,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL),
                    (?1, '/two.wav', 'Two', 'Artist B', 'First', 'WAV', 0, 3.0,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 4)",
            [first_album],
        )?;
        let stats = library.stats()?;
        assert_eq!(
            (
                stats.tracks,
                stats.albums,
                stats.artists,
                stats.total_length,
                stats.total_size,
                stats.unknown_sizes
            ),
            (2, 1, 2, 5.0, 4, 1)
        );

        library.conn.execute(
            "UPDATE items SET album_id = ?1, artist = 'Artist B',
                    length = 7.0, file_size = 8
             WHERE title = 'One'",
            [second_album],
        )?;
        let stats = library.stats()?;
        assert_eq!(
            (
                stats.tracks,
                stats.albums,
                stats.artists,
                stats.total_length,
                stats.total_size,
                stats.unknown_sizes
            ),
            (2, 2, 1, 10.0, 12, 0)
        );

        library
            .conn
            .execute("DELETE FROM items WHERE title = 'Two'", [])?;
        let stats = library.stats()?;
        assert_eq!(
            (
                stats.tracks,
                stats.albums,
                stats.artists,
                stats.total_length,
                stats.total_size,
                stats.unknown_sizes
            ),
            (1, 1, 1, 7.0, 8, 0)
        );
        Ok(())
    }

    #[test]
    fn album_substrings_treat_like_metacharacters_literally() -> Result<()> {
        let library = Library::open_in_memory()?;
        library.conn.execute(
            "INSERT INTO albums (album, albumartist, added) VALUES
             ('100% Real', 'Artist', '2024-01-01T00:00:00Z'),
             ('100X Real', 'Artist', '2024-01-01T00:00:00Z')",
            [],
        )?;

        let albums = library.query_albums(Some("100%"))?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].album, "100% Real");
        Ok(())
    }

    #[test]
    fn invalid_timestamps_are_audited_and_never_coerced_to_epoch() -> Result<()> {
        let library = Library::open_in_memory()?;
        library.conn.execute(
            "INSERT INTO albums (album, albumartist, added)
             VALUES ('Broken', 'Artist', 'not-a-timestamp')",
            [],
        )?;

        let audit = library.audit()?;
        assert!(audit.issues.iter().any(|issue| matches!(
            issue,
            AuditIssue::InvalidTimestamp {
                table: "albums",
                field: "added",
                ..
            }
        )));
        assert!(library.query_albums(None).is_err());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_preserves_a_destination_that_lost_the_race() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"same bytes")?;
        std::fs::write(&staged, b"same bytes")?;
        std::fs::write(&destination, b"same bytes")?;
        let hash = hash_path(&source)?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportCopy,
            &[JournalFile {
                source,
                staged: staged.clone(),
                destination: destination.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: None,
                owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "staged")?;
        library.set_operation_state(&operation, "failed", None)?;
        let report = library.recover_pending()?;
        assert_eq!(report.unresolved, [] as [std::string::String; 0]);
        assert!(!staged.exists());
        assert!(destination.exists());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn regular_cleanup_preserves_a_replaced_parent() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let parent = temporary.path().join("staging");
        let moved_parent = temporary.path().join("moved-staging");
        std::fs::create_dir(&parent)?;
        let staged = parent.join("retained.stage");
        std::fs::write(&staged, b"owned audio")?;
        let file = JournalFile {
            source: temporary.path().join("source.flac"),
            staged: staged.clone(),
            destination: temporary.path().join("destination.flac"),
            content_hash: Some(hash_path(&staged)?),
            sha256: None,
            source_identity: None,
            owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
            role: "track".into(),
            state: "prepared".into(),
        };
        let result = remove_if_owned_with(&staged, &file, |_acquired| {
            std::fs::rename(&parent, &moved_parent)?;
            std::fs::create_dir(&parent)?;
            std::fs::write(&staged, b"newcomer")?;
            Ok(())
        });
        assert_eq!(
            std::fs::read(&staged).ok().as_deref(),
            Some(b"newcomer".as_slice()),
            "regular recovery deleted a file in the replacement parent: {result:?}"
        );
        result?;
        assert!(std::fs::read_dir(&moved_parent)?.next().is_none());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn regular_cleanup_preserves_an_acquired_replacement() -> Result<()> {
        for replacement in [b"newcomer".as_slice(), b"owned audio".as_slice()] {
            let temporary = tempfile::tempdir()?;
            let staged = temporary.path().join("retained.stage");
            let preserved = temporary.path().join("preserved-original");
            std::fs::write(&staged, b"owned audio")?;
            let file = JournalFile {
                source: temporary.path().join("source.flac"),
                staged: staged.clone(),
                destination: temporary.path().join("destination.flac"),
                content_hash: Some(hash_path(&staged)?),
                sha256: None,
                source_identity: None,
                owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
                role: "tag-rewrite".into(),
                state: "prepared".into(),
            };
            let (mut library, plan, operation) =
                recovery_plan_fixture(OperationKind::TagWrite, "prepared", Some(3))?;
            library.append_operation_file(&operation, &file)?;
            let original_plan = serde_json::to_value(library.durable_plan(&plan)?)?;
            let original_events = serde_json::to_value(library.plan_events(&plan)?)?;
            let result = remove_if_owned_with(&staged, &file, |acquired| {
                std::fs::rename(acquired, &preserved)?;
                std::fs::write(acquired, replacement)?;
                Ok(())
            });
            assert_eq!(
                std::fs::read(&staged).ok().as_deref(),
                Some(replacement),
                "regular recovery deleted an acquired replacement: {result:?}"
            );
            assert!(result.is_err(), "regular recovery accepted a replacement");
            for _ in 0..2 {
                assert_eq!(library.recover_pending()?.unresolved.len(), 1);
                assert_eq!(
                    serde_json::to_value(library.durable_plan(&plan)?)?,
                    original_plan,
                    "uncertain ownership changed the linked Running plan"
                );
                assert_eq!(
                    serde_json::to_value(library.plan_events(&plan)?)?,
                    original_events,
                    "uncertain ownership changed the linked plan events"
                );
                assert_eq!(std::fs::read(&staged)?, replacement);
                assert_eq!(std::fs::read(&preserved)?, b"owned audio");
            }
            assert!(library
                .pending_operations()?
                .iter()
                .any(|pending| pending.id == operation));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_requires_matching_digests_when_identity_is_unchanged() -> Result<()> {
        for (replacement, sha256) in [
            (Some(b"replaced".as_slice()), None),
            (None, Some("0".repeat(64))),
        ] {
            let temporary = tempfile::tempdir()?;
            let staged = temporary.path().join("retained.stage");
            std::fs::write(&staged, b"original")?;
            let metadata = std::fs::metadata(&staged)?;
            let identity = file_identity(&metadata);
            let file = JournalFile {
                source: temporary.path().join("source.flac"),
                staged: staged.clone(),
                destination: temporary.path().join("destination.flac"),
                content_hash: Some(hash_path(&staged)?),
                sha256,
                source_identity: None,
                owned_identity: Some(identity.clone()),
                role: "track".into(),
                state: "prepared".into(),
            };
            let mut library = Library::open_in_memory()?;
            let operation =
                library.create_operation(OperationKind::ImportCopy, std::slice::from_ref(&file))?;
            if let Some(bytes) = replacement {
                std::fs::write(&staged, bytes)?;
                std::fs::File::open(&staged)?.set_modified(metadata.modified()?)?;
            }
            assert_eq!(file_identity(&std::fs::metadata(&staged)?), identity);
            let expected = replacement.unwrap_or(b"original");

            for _ in 0..2 {
                let report = library.recover_pending()?;
                assert_eq!(
                    std::fs::read(&staged).ok().as_deref(),
                    Some(expected),
                    "recovery removed a file without matching digest evidence: {report:?}"
                );
                assert_eq!(report.unresolved.len(), 1);
                assert!(library
                    .pending_operations()?
                    .iter()
                    .any(|pending| pending.id == operation));
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_rejects_a_replacement_fifo_before_opening_it() -> Result<()> {
        use rustix::fs::{mkfifoat, open, Mode, OFlags, CWD};
        use std::os::unix::fs::FileTypeExt;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        const CHILD_DATABASE: &str = "RSBTS_TEST_REPLACEMENT_FIFO_DATABASE";
        if let Some(database) = std::env::var_os(CHILD_DATABASE) {
            let mut library = Library::open(Path::new(&database))?;
            assert_eq!(library.recover_pending()?.unresolved.len(), 1);
            assert_eq!(library.pending_operations()?.len(), 1);
            return Ok(());
        }

        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("library.db");
        let staged = temporary.path().join("retained.stage");
        let preserved = temporary.path().join("preserved-original");
        let probe = temporary.path().join("fifo-probe");
        std::fs::write(&staged, b"owned audio")?;
        let library = Library::open(&database)?;
        library.create_operation(
            OperationKind::ImportCopy,
            &[JournalFile {
                source: temporary.path().join("source.flac"),
                staged: staged.clone(),
                destination: temporary.path().join("destination.flac"),
                content_hash: Some(hash_path(&staged)?),
                sha256: None,
                source_identity: None,
                owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        drop(library);
        std::fs::rename(&staged, &preserved)?;
        mkfifoat(CWD, &staged, Mode::RUSR | Mode::WUSR).map_err(std::io::Error::from)?;
        // Keep the probe available while recovery temporarily renames the FIFO.
        std::fs::hard_link(&staged, &probe)?;
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "db::tests::rollback_rejects_a_replacement_fifo_before_opening_it",
            ])
            .env(CHILD_DATABASE, &database)
            .stdout(Stdio::null())
            .spawn()?;
        let result = (|| -> std::io::Result<_> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut opened_fifo = false;
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok((status, opened_fifo));
                }
                match open(&probe, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
                    Ok(writer) => {
                        opened_fifo = true;
                        // EOF releases the child's attempted read before the assertion.
                        drop(writer);
                    }
                    Err(rustix::io::Errno::NXIO) => {}
                    Err(error) => return Err(error.into()),
                }
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "FIFO recovery child did not exit",
                    ));
                }
                std::thread::yield_now();
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let (status, opened_fifo) = result?;
        assert!(status.success(), "FIFO recovery child failed: {status}");
        assert!(
            !opened_fifo,
            "recovery opened a replaced FIFO before checking identity"
        );
        assert!(std::fs::symlink_metadata(&staged)?.file_type().is_fifo());
        assert_eq!(std::fs::read(&preserved)?, b"owned audio");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_resumes_a_regular_acquisition() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let staged = temporary.path().join("retained.stage");
        std::fs::write(&staged, b"owned audio")?;
        let file = JournalFile {
            source: temporary.path().join("source.flac"),
            staged: staged.clone(),
            destination: temporary.path().join("destination.flac"),
            content_hash: Some(hash_path(&staged)?),
            sha256: None,
            source_identity: None,
            owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
            role: "track".into(),
            state: "staged".into(),
        };
        let mut library = Library::open_in_memory()?;
        let operation =
            library.create_operation(OperationKind::ImportCopy, std::slice::from_ref(&file))?;
        library.set_file_state(&operation, 0, "staged")?;
        let acquired = owned_cleanup_path(&staged, &file)?;
        std::fs::rename(&staged, &acquired)?;

        for _ in 0..2 {
            assert_eq!(
                library.recover_pending()?.unresolved,
                [] as [std::string::String; 0]
            );
            assert!(!acquired.exists(), "rollback abandoned an acquired file");
            assert!(!staged.exists());
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_removes_a_hard_link_finalized_by_rsbts() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"audio")?;
        std::fs::write(&staged, b"audio")?;
        std::fs::hard_link(&staged, &destination)?;
        let hash = hash_path(&source)?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportCopy,
            &[JournalFile {
                source,
                staged: staged.clone(),
                destination: destination.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: None,
                owned_identity: Some(file_identity(&std::fs::metadata(&staged)?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "staged")?;
        library.set_operation_state(&operation, "failed", None)?;
        let report = library.recover_pending()?;
        assert_eq!(report.unresolved, [] as [std::string::String; 0]);
        assert!(!staged.exists());
        assert!(!destination.exists());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn link_rollback_accepts_both_recorded_content_digests() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let destination = temporary.path().join("link");
        std::fs::write(&source, b"audio")?;
        std::os::unix::fs::symlink(&source, &destination)?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportLink,
            &[JournalFile {
                source: source.clone(),
                staged: temporary.path().join("stage"),
                destination: destination.clone(),
                content_hash: Some(hash_path(&source)?),
                sha256: Some(digest_file(&source)?.sha256().to_owned()),
                source_identity: Some(file_identity(&source.metadata()?)),
                owned_identity: Some(file_identity(&destination.symlink_metadata()?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "finalized")?;
        for _ in 0..2 {
            assert_eq!(library.recover_pending()?.unresolved, [] as [String; 0]);
            assert!(!destination.is_symlink());
            assert_eq!(std::fs::read(&source)?, b"audio");
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rollback_removes_a_finalized_import_link_owned_by_rsbts() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"audio")?;
        std::os::unix::fs::symlink(&source, &staged)?;
        std::fs::hard_link(&staged, &destination)?;
        let owned_identity = file_identity(&std::fs::symlink_metadata(&staged)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportLink,
            &[JournalFile {
                source,
                staged: staged.clone(),
                destination: destination.clone(),
                content_hash: Some(hash_path(&staged)?),
                sha256: None,
                source_identity: None,
                owned_identity: Some(owned_identity),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "finalized")?;
        library.set_operation_state(&operation, "failed", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.recovered_operations, [operation]);
        assert!(!staged.is_symlink());
        assert!(!destination.is_symlink());
        Ok(())
    }

    #[test]
    fn rollback_preserves_an_identical_replacement_after_finalization() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        let replaced = temporary.path().join("rsbts-finalized");
        std::fs::write(&source, b"audio")?;
        std::fs::write(&staged, b"audio")?;
        std::fs::hard_link(&staged, &destination)?;
        let hash = hash_path(&source)?;
        let owned_identity = file_identity(&std::fs::metadata(&destination)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportCopy,
            &[JournalFile {
                source,
                staged: staged.clone(),
                destination: destination.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: None,
                owned_identity: Some(owned_identity),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "finalized")?;
        std::fs::remove_file(&staged)?;
        std::fs::rename(&destination, replaced)?;
        std::fs::write(&destination, b"audio")?;
        library.set_operation_state(&operation, "failed", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(std::fs::read(destination)?, b"audio");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn recovery_preserves_the_only_copy_for_unknown_journal_states() -> Result<()> {
        for (state, file_state) in [("unknown", "finalized"), ("finalizing", "unknown")] {
            let temporary = tempfile::tempdir()?;
            let destination = temporary.path().join("destination");
            std::fs::write(&destination, b"only copy")?;
            let mut library = Library::open_in_memory()?;
            let id = library.create_operation(
                OperationKind::ImportMove,
                &[JournalFile {
                    source: temporary.path().join("source"),
                    staged: temporary.path().join("stage"),
                    destination: destination.clone(),
                    content_hash: Some(hash_path(&destination)?),
                    sha256: None,
                    source_identity: None,
                    owned_identity: Some(file_identity(&destination.metadata()?)),
                    role: "track".into(),
                    state: "prepared".into(),
                }],
            )?;
            library.set_file_state(&id, 0, file_state)?;
            library.set_operation_state(&id, state, None)?;
            for _ in 0..2 {
                let report = library.recover_pending()?;
                assert_eq!(std::fs::read(&destination)?, b"only copy");
                assert_eq!(report.unresolved.len(), 1);
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn move_recovery_rejects_a_redirected_destination_parent() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let parent = temporary.path().join("library");
        let moved = temporary.path().join("detached");
        std::fs::create_dir(&parent)?;
        let destination = parent.join("destination");
        std::fs::write(&source, b"audio")?;
        std::fs::copy(&source, &destination)?;
        let mut library = Library::open_in_memory()?;
        let id = library.create_operation(
            OperationKind::ImportMove,
            &[JournalFile {
                source: source.clone(),
                staged: parent.join("staged"),
                destination: destination.clone(),
                content_hash: Some(hash_path(&destination)?),
                sha256: Some(digest_file(&destination)?.sha256().to_owned()),
                source_identity: Some(file_identity(&source.metadata()?)),
                owned_identity: Some(file_identity(&destination.metadata()?)),
                role: "track".into(),
                state: "finalized".into(),
            }],
        )?;
        library.set_operation_state(&id, "cleanup-pending", None)?;
        std::fs::rename(&parent, &moved)?;
        std::os::unix::fs::symlink(&moved, &parent)?;
        for _ in 0..2 {
            let report = library.recover_pending()?;
            assert_eq!(std::fs::read(&source)?, b"audio");
            assert_eq!(report.unresolved.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn committed_move_recovery_preserves_a_changed_source() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"original audio")?;
        std::fs::write(&destination, b"original audio")?;
        let hash = hash_path(&source)?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportMove,
            &[JournalFile {
                source: source.clone(),
                staged,
                destination: destination.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: Some(file_identity(&std::fs::metadata(&source)?)),
                owned_identity: Some(file_identity(&std::fs::metadata(&destination)?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_operation_state(&operation, "db-committed", None)?;
        std::fs::write(&source, b"replacement audio")?;

        let report = library.recover_pending()?;

        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(std::fs::read(&source)?, b"replacement audio");
        let state: String = library.conn.query_row(
            "SELECT state FROM operation_journal WHERE id = ?1",
            [&operation],
            |row| row.get(0),
        )?;
        assert_eq!(state, "db-committed");

        let preserved = temporary.path().join("preserved-replacement");
        std::fs::rename(&source, preserved)?;
        std::fs::write(&source, b"original audio")?;
        let report = library.recover_pending()?;
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(std::fs::read(source)?, b"original audio");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn committed_move_recovery_preserves_source_without_verified_destination() -> Result<()> {
        for replace_identity in [true, false] {
            let temporary = tempfile::tempdir()?;
            let source = temporary.path().join("source");
            let destination = temporary.path().join("destination");
            std::fs::write(&source, b"original audio")?;
            std::fs::write(&destination, b"original audio")?;
            let metadata = std::fs::metadata(&destination)?;
            let owned_identity = file_identity(&metadata);
            let mut library = Library::open_in_memory()?;
            let operation = library.create_operation(
                OperationKind::ImportMove,
                &[JournalFile {
                    source: source.clone(),
                    staged: temporary.path().join("staged"),
                    destination: destination.clone(),
                    content_hash: Some(hash_path(&source)?),
                    sha256: None,
                    source_identity: Some(file_identity(&std::fs::metadata(&source)?)),
                    owned_identity: Some(owned_identity.clone()),
                    role: "track".into(),
                    state: "finalized".into(),
                }],
            )?;
            library.set_operation_state(&operation, "db-committed", None)?;
            let expected_destination = if replace_identity {
                std::fs::rename(&destination, temporary.path().join("preserved-destination"))?;
                std::fs::write(&destination, b"original audio")?;
                assert_ne!(
                    file_identity(&std::fs::metadata(&destination)?),
                    owned_identity
                );
                b"original audio"
            } else {
                std::fs::write(&destination, b"replaced audio")?;
                std::fs::File::open(&destination)?.set_modified(metadata.modified()?)?;
                assert_eq!(
                    file_identity(&std::fs::metadata(&destination)?),
                    owned_identity
                );
                b"replaced audio"
            };

            for _ in 0..2 {
                let report = library.recover_pending()?;
                assert_eq!(
                    std::fs::read(&source).ok().as_deref(),
                    Some(b"original audio".as_slice()),
                    "move recovery deleted its source without a verified destination: {report:?}"
                );
                assert_eq!(std::fs::read(&destination)?, expected_destination);
                assert_eq!(report.unresolved.len(), 1);
                assert!(library
                    .pending_operations()?
                    .iter()
                    .any(|pending| pending.id == operation));
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn committed_move_recovery_removes_the_original_source() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"audio")?;
        std::fs::write(&destination, b"audio")?;
        let hash = hash_path(&source)?;
        let identity = file_identity(&std::fs::metadata(&source)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::ImportMove,
            &[JournalFile {
                source: source.clone(),
                staged,
                destination: destination.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: Some(identity),
                owned_identity: Some(file_identity(&std::fs::metadata(&destination)?)),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_operation_state(&operation, "db-committed", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.recovered_operations, [operation]);
        assert!(!source.exists());
        assert_eq!(std::fs::read(destination)?, b"audio");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn uncommitted_removal_recovery_restores_a_regular_file() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        std::fs::write(&staged, b"audio")?;
        let hash = hash_path(&staged)?;
        let identity = file_identity(&std::fs::metadata(&staged)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::RemoveDelete,
            &[JournalFile {
                source: source.clone(),
                staged: staged.clone(),
                destination: source.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: Some(identity.clone()),
                owned_identity: Some(identity),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "quarantined")?;
        library.set_operation_state(&operation, "staging", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.recovered_operations, [operation]);
        assert_eq!(std::fs::read(source)?, b"audio");
        assert!(!staged.exists());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn quarantine_restore_preserves_unowned_hard_links() -> Result<()> {
        for replacement in [b"newcomer".as_slice(), b"owned audio".as_slice()] {
            let temporary = tempfile::tempdir()?;
            let source = temporary.path().join("source");
            let staged = temporary.path().join("staged");
            let original = temporary.path().join("preserved-original");
            std::fs::write(&source, b"owned audio")?;
            let identity = file_identity(&std::fs::metadata(&source)?);
            let mut library = Library::open_in_memory()?;
            let operation = library.create_operation(
                OperationKind::RemoveDelete,
                &[JournalFile {
                    source: source.clone(),
                    staged: staged.clone(),
                    destination: source.clone(),
                    content_hash: Some(hash_path(&source)?),
                    sha256: None,
                    source_identity: Some(identity.clone()),
                    owned_identity: Some(identity),
                    role: "track".into(),
                    state: "quarantined".into(),
                }],
            )?;
            std::fs::rename(&source, &original)?;
            std::fs::write(&source, replacement)?;
            std::fs::hard_link(&source, &staged)?;

            for _ in 0..2 {
                let report = library.recover_pending()?;
                assert_eq!(
                    std::fs::read(&staged).ok().as_deref(),
                    Some(replacement),
                    "quarantine recovery deleted an unowned hard link: {report:?}"
                );
                assert_eq!(report.unresolved.len(), 1);
                assert_eq!(std::fs::read(&source)?, replacement);
                assert_eq!(std::fs::read(&original)?, b"owned audio");
            }
            assert!(library
                .pending_operations()?
                .iter()
                .any(|pending| pending.id == operation));
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn anchored_verification_distinguishes_replacement_from_content_change() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = AnchoredRoot::open(temporary.path())?;
        let path = temporary.path().join("track");
        let original = temporary.path().join("original");
        std::fs::write(&path, b"audio")?;
        let mut file = JournalFile {
            source: original.clone(),
            staged: temporary.path().join("staged"),
            destination: path.clone(),
            content_hash: Some(hash_path(&path)?),
            sha256: Some(digest_file(&path)?.sha256().to_owned()),
            source_identity: None,
            owned_identity: Some(file_identity(&path.metadata()?)),
            role: "track".into(),
            state: "finalized".into(),
        };
        verify_owned_anchored(&root, &path, &file)?;
        std::fs::rename(&path, &original)?;
        std::fs::copy(&original, &path)?;
        // A digest match cannot authorize a different directory entry.
        assert!(matches!(
            verify_owned_anchored(&root, &path, &file),
            Err(Error::Recovery(detail)) if detail.contains("replaced journal path")
        ));
        file.owned_identity = Some(file_identity(&path.metadata()?));
        file.role = "symlink".into();
        assert!(matches!(
            verify_owned_anchored(&root, &path, &file),
            Err(Error::Recovery(detail)) if detail.contains("replaced journal path")
        ));
        file.role = "track".into();
        file.content_hash = Some("different".into());
        assert!(matches!(
            verify_owned_anchored(&root, &path, &file),
            Err(Error::Recovery(detail)) if detail.contains("changed journal path")
        ));
        assert_eq!(std::fs::read(&original)?, std::fs::read(&path)?);
        Ok(())
    }

    #[test]
    fn committed_removal_requires_the_recorded_ownership_and_contents() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let staged = temporary.path().join("staged");
        std::fs::write(&staged, b"audio")?;
        let identity = file_identity(&staged.metadata()?);
        let digests = digest_file(&staged)?;
        let file = JournalFile {
            source: temporary.path().join("source"),
            staged: staged.clone(),
            destination: PathBuf::new(),
            content_hash: Some(digests.blake3().to_owned()),
            sha256: Some(digests.sha256().to_owned()),
            source_identity: Some(identity.clone()),
            owned_identity: Some(identity),
            role: "track".into(),
            state: "quarantined".into(),
        };
        for invalid in [
            JournalFile {
                owned_identity: Some("different".into()),
                ..file.clone()
            },
            JournalFile {
                content_hash: Some("different".into()),
                ..file.clone()
            },
            JournalFile {
                sha256: Some("different".into()),
                ..file
            },
        ] {
            let mut library = Library::open_in_memory()?;
            let operation = library.create_operation(OperationKind::RemoveDelete, &[invalid])?;
            library.set_file_state(&operation, 0, "quarantined")?;
            library.set_operation_state(&operation, "db-committed", None)?;
            for _ in 0..2 {
                assert_eq!(library.recover_pending()?.unresolved.len(), 1);
                assert_eq!(std::fs::read(&staged)?, b"audio");
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn committed_projection_preserves_the_stage_without_a_verified_destination() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let staged = temporary.path().join("staged");
        let destination = temporary.path().join("destination");
        std::fs::write(&staged, b"only copy")?;
        let file = JournalFile {
            source: temporary.path().join("source"),
            staged: staged.clone(),
            destination: destination.clone(),
            content_hash: Some(hash_path(&staged)?),
            sha256: Some(digest_file(&staged)?.sha256().to_owned()),
            source_identity: Some(file_identity(&staged.metadata()?)),
            owned_identity: Some(file_identity(&staged.metadata()?)),
            role: "path-projection".into(),
            state: "finalized".into(),
        };
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::PathWrite, &[file])?;
        library.set_file_state(&operation, 0, "finalized")?;
        library.set_operation_state(&operation, "db-committed", None)?;
        for _ in 0..2 {
            assert_eq!(library.recover_pending()?.unresolved.len(), 1);
            assert_eq!(std::fs::read(&staged)?, b"only copy");
        }
        std::fs::rename(&staged, &destination)?;
        assert_eq!(library.recover_pending()?.recovered_operations, [operation]);
        assert_eq!(std::fs::read(&destination)?, b"only copy");
        Ok(())
    }

    #[test]
    fn committed_removal_recovery_retains_the_quarantine() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let staged = temporary.path().join("staged");
        std::fs::write(&staged, b"audio")?;
        let hash = hash_path(&staged)?;
        let identity = file_identity(&std::fs::metadata(&staged)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::RemoveDelete,
            &[JournalFile {
                source,
                staged: staged.clone(),
                destination: PathBuf::new(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: Some(identity.clone()),
                owned_identity: Some(identity),
                role: "track".into(),
                state: "prepared".into(),
            }],
        )?;
        library.set_file_state(&operation, 0, "quarantined")?;
        library.set_operation_state(&operation, "db-committed", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.recovered_operations, [operation]);
        assert_eq!(std::fs::read(staged)?, b"audio");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn purge_recovery_requires_matching_symlink_evidence() -> Result<()> {
        for (matching_hash, sha256, should_remove) in [
            (false, None, false),
            (true, Some("0".repeat(64)), false),
            (true, None, true),
        ] {
            let temporary = tempfile::tempdir()?;
            let target = temporary.path().join("target.flac");
            let staged = temporary.path().join("retained-link.flac");
            std::fs::write(&target, b"audio")?;
            std::os::unix::fs::symlink(&target, &staged)?;
            let identity = file_identity(&std::fs::symlink_metadata(&staged)?);
            let mut library = Library::open_in_memory()?;
            let operation = library.create_operation(
                OperationKind::PurgeDelete,
                &[JournalFile {
                    source: temporary.path().join("source-link.flac"),
                    staged: staged.clone(),
                    destination: temporary.path().join("source-link.flac"),
                    content_hash: Some(if matching_hash {
                        journal_hash_path(&staged, "symlink")?
                    } else {
                        "0".repeat(64)
                    }),
                    sha256,
                    source_identity: Some(identity.clone()),
                    owned_identity: Some(identity),
                    role: "symlink".into(),
                    state: "quarantined".into(),
                }],
            )?;
            library.set_operation_state(&operation, "db-committed", None)?;

            let report = library.recover_pending()?;

            if should_remove {
                assert!(
                    !journal_entry_exists(&staged)?,
                    "purge recovery retained a verified symbolic link: {report:?}"
                );
                assert_eq!(report.recovered_operations, [operation]);
            } else {
                assert_eq!(
                    std::fs::read_link(&staged).ok().as_deref(),
                    Some(target.as_path()),
                    "purge recovery removed a link without matching evidence: {report:?}"
                );
                assert_eq!(report.unresolved.len(), 1);
                assert!(library
                    .pending_operations()?
                    .iter()
                    .any(|pending| pending.id == operation));
            }
            assert_eq!(std::fs::read(&target)?, b"audio");
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn purge_recovery_preserves_a_replaced_parent() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let parent = temporary.path().join("quarantine");
        let moved_parent = temporary.path().join("moved-quarantine");
        std::fs::create_dir(&parent)?;
        let staged = parent.join("retained.purge");
        std::fs::write(&staged, b"audio")?;
        let identity = file_identity(&std::fs::metadata(&staged)?);
        let file = JournalFile {
            source: parent.join("retained.delete"),
            staged: staged.clone(),
            destination: parent.join("retained.delete"),
            content_hash: Some(hash_path(&staged)?),
            sha256: None,
            source_identity: Some(identity.clone()),
            owned_identity: Some(identity),
            role: "purge-retained-file".into(),
            state: "quarantined".into(),
        };
        let mut library = Library::open_in_memory()?;
        let operation =
            library.create_operation(OperationKind::PurgeDelete, std::slice::from_ref(&file))?;
        library.set_operation_state(&operation, "db-committed", None)?;

        let result = cleanup_purge_file_with(&operation, 0, &file, |_acquired| {
            std::fs::rename(&parent, &moved_parent)?;
            std::fs::create_dir(&parent)?;
            std::fs::write(&staged, b"replacement")?;
            Ok(())
        });
        assert_eq!(
            std::fs::read(&staged).ok().as_deref(),
            Some(b"replacement".as_slice()),
            "purge recovery deleted a file in the replacement parent: {result:?}"
        );
        result?;
        library.complete_operation(&operation)?;
        for _ in 0..2 {
            assert_eq!(
                library.recover_pending()?.unresolved,
                [] as [std::string::String; 0]
            );
            assert_eq!(std::fs::read(&staged)?, b"replacement");
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn purge_recovery_preserves_an_acquired_replacement() -> Result<()> {
        for replacement in [b"replacement".as_slice(), b"audio".as_slice()] {
            let temporary = tempfile::tempdir()?;
            let staged = temporary.path().join("retained.purge");
            let preserved = temporary.path().join("preserved-original");
            std::fs::write(&staged, b"audio")?;
            let identity = file_identity(&std::fs::metadata(&staged)?);
            let file = JournalFile {
                source: temporary.path().join("retained.delete"),
                staged: staged.clone(),
                destination: temporary.path().join("retained.delete"),
                content_hash: Some(hash_path(&staged)?),
                sha256: None,
                source_identity: Some(identity.clone()),
                owned_identity: Some(identity),
                role: "purge-retained-file".into(),
                state: "quarantined".into(),
            };
            let mut library = Library::open_in_memory()?;
            let operation = library
                .create_operation(OperationKind::PurgeDelete, std::slice::from_ref(&file))?;
            library.set_operation_state(&operation, "db-committed", None)?;

            let result = cleanup_purge_file_with(&operation, 0, &file, |acquired| {
                std::fs::rename(acquired, &preserved)?;
                std::fs::write(acquired, replacement)?;
                Ok(())
            });
            assert_eq!(
                std::fs::read(&staged).ok().as_deref(),
                Some(replacement),
                "purge recovery deleted an acquired replacement: {result:?}"
            );
            assert!(result.is_err(), "purge recovery accepted a replacement");
            assert_eq!(std::fs::read(&preserved)?, b"audio");
            for _ in 0..2 {
                assert_eq!(library.recover_pending()?.unresolved.len(), 1);
                assert_eq!(std::fs::read(&staged)?, replacement);
                assert_eq!(std::fs::read(&preserved)?, b"audio");
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn purge_recovery_resumes_an_interrupted_acquisition() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let staged = temporary.path().join("retained.purge");
        std::fs::write(&staged, b"audio")?;
        let identity = file_identity(&std::fs::metadata(&staged)?);
        let file = JournalFile {
            source: temporary.path().join("retained.delete"),
            staged: staged.clone(),
            destination: temporary.path().join("retained.delete"),
            content_hash: Some(hash_path(&staged)?),
            sha256: None,
            source_identity: Some(identity.clone()),
            owned_identity: Some(identity),
            role: "purge-retained-file".into(),
            state: "quarantined".into(),
        };
        let mut library = Library::open_in_memory()?;
        let operation =
            library.create_operation(OperationKind::PurgeDelete, std::slice::from_ref(&file))?;
        library.set_operation_state(&operation, "db-committed", None)?;
        let acquired = purge_cleanup_path(&operation, 0, &staged)?;
        std::fs::rename(&staged, &acquired)?;

        for _ in 0..2 {
            assert_eq!(
                library.recover_pending()?.unresolved,
                [] as [std::string::String; 0]
            );
            assert!(
                !acquired.exists(),
                "purge recovery abandoned its acquired file"
            );
            assert!(!staged.exists());
        }
        Ok(())
    }

    fn metadata_fixture(metadata: &ExtendedMetadata) -> Result<(Library, i64)> {
        let library = Library::open_in_memory()?;
        library.conn.execute(
            "INSERT INTO items
                 (path, title, artist, album, albumartist, genre, year, track, disc,
                  format, bitrate, length, added, mtime, singleton)
             VALUES ('/generated/track.flac', 'Title', 'Artist', 'Album',
                     'Album Artist', 'Rock', 2020, 1, 1, 'FLAC', 1, 1.0,
                     '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z', 1)",
            [],
        )?;
        let id = library.conn.last_insert_rowid();
        let transaction = library.conn.unchecked_transaction()?;
        save_extended_metadata(&transaction, "item", id, metadata)?;
        save_external_ids(&transaction, "item", id, metadata.external_ids.iter())?;
        transaction.commit()?;
        Ok((library, id))
    }

    #[test]
    fn tag_updates_persist_native_metadata_snapshots() -> Result<()> {
        let (library, id) = metadata_fixture(&ExtendedMetadata::default())?;
        let mut item = library.query_items(&Query::all())?.remove(0);
        item.year = Some(2024);
        item.extended = ExtendedMetadata {
            date: crate::PartialDate {
                year: Some(2024),
                month: Some(3),
                day: Some(2),
            },
            original_date: crate::PartialDate {
                year: Some(1999),
                month: None,
                day: None,
            },
            track_total: Some(12),
            disc_total: Some(2),
            compilation: Some(false),
            label: Some("Label".into()),
            catalog_number: Some("CAT-1".into()),
            country: Some("GB".into()),
            media: Some("CD".into()),
            language: Some("en".into()),
            artists: vec!["Artist".into(), "Guest".into()],
            album_artists: vec!["Album Artist".into(), "Guest".into()],
            genres: vec!["Rock".into(), "Folk".into()],
            composers: vec!["Composer".into()],
            ..ExtendedMetadata::default()
        };
        item.extended
            .flexible_fields
            .insert("work".into(), FlexibleValue::String("New work".into()));
        library.update_items(&[(id, item.clone())])?;
        assert_eq!(
            library.query_items(&Query::all())?[0].extended,
            item.extended
        );
        Ok(())
    }

    #[test]
    fn tag_updates_preserve_unrelated_flexible_fields() -> Result<()> {
        let mut metadata = ExtendedMetadata::default();
        metadata
            .flexible_fields
            .insert("user_rating".into(), FlexibleValue::Integer(5));
        let (library, id) = metadata_fixture(&metadata)?;
        let mut item = library.query_items(&Query::all())?.remove(0);
        item.extended = ExtendedMetadata::default();
        library.update_items(&[(id, item)])?;
        assert_eq!(
            library.query_items(&Query::all())?[0]
                .extended
                .flexible_fields
                .get("user_rating"),
            Some(&FlexibleValue::Integer(5))
        );
        Ok(())
    }

    #[test]
    fn tag_updates_clear_absent_native_flexible_fields() -> Result<()> {
        let mut metadata = ExtendedMetadata::default();
        metadata
            .flexible_fields
            .insert("work".into(), FlexibleValue::String("Old work".into()));
        let (library, id) = metadata_fixture(&metadata)?;
        let mut item = library.query_items(&Query::all())?.remove(0);
        item.extended = ExtendedMetadata::default();
        library.update_items(&[(id, item)])?;
        assert!(!library.query_items(&Query::all())?[0]
            .extended
            .flexible_fields
            .contains_key("work"));
        Ok(())
    }

    #[test]
    fn tag_updates_preserve_identity_invalidation_for_supported_aliases() -> Result<()> {
        let mut metadata = ExtendedMetadata::default();
        for kind in [
            "recording",
            "track",
            "release_track",
            "release-track",
            "release",
            "legacy",
        ] {
            metadata.external_ids.push(ExternalId::new_typed(
                "musicbrainz",
                kind,
                "123e4567-e89b-12d3-a456-426614174000",
            )?);
        }
        let (library, id) = metadata_fixture(&metadata)?;
        let mut item = library.query_items(&Query::all())?.remove(0);
        item.title = "Changed".into();
        item.year = Some(2024);
        library.update_items(&[(id, item)])?;
        assert_eq!(
            library.query_items(&Query::all())?[0].extended.external_ids,
            [] as [ExternalId; 0]
        );
        Ok(())
    }

    #[test]
    fn tag_updates_require_the_original_item_and_path() -> Result<()> {
        let (library, id) = metadata_fixture(&ExtendedMetadata::default())?;
        let mut item = library.query_items(&Query::all())?.remove(0);
        let original = item.title.clone();
        item.title = "Different file".into();
        item.id = Some(id + 1);
        assert!(library.update_item(id, &item).is_err());
        item.id = None;
        item.path.set_file_name("different.flac");
        assert!(library.update_item(id, &item).is_err());
        assert_eq!(library.query_items(&Query::all())?[0].title, original);
        Ok(())
    }

    #[test]
    fn failed_tag_updates_roll_back_extended_metadata() -> Result<()> {
        let metadata = ExtendedMetadata {
            label: Some("Original".into()),
            ..ExtendedMetadata::default()
        };
        let (library, id) = metadata_fixture(&metadata)?;
        let before = library.query_items(&Query::all())?.remove(0);
        let mut changed = before.clone();
        changed.title = "Changed".into();
        changed.extended.label = Some("Changed label".into());
        changed.id = None;
        let result = library.update_items(&[(id, changed.clone()), (id + 1, changed)]);
        assert!(result.is_err());
        let stored = library.query_items(&Query::all())?.remove(0);
        assert_eq!(stored.extended, before.extended);
        assert_eq!(stored.title, before.title);
        Ok(())
    }

    #[test]
    fn explicit_modifications_replace_stale_projection_metadata() -> Result<()> {
        let metadata = ExtendedMetadata {
            date: crate::PartialDate {
                year: Some(2020),
                month: Some(2),
                day: Some(3),
            },
            artists: vec!["Old artist".into(), "Guest".into()],
            album_artists: vec!["Old album artist".into()],
            genres: vec!["Old genre".into()],
            ..ExtendedMetadata::default()
        };
        let (library, id) = metadata_fixture(&metadata)?;
        library.modify_items(
            &[id],
            &[
                "artist=New artist".into(),
                "albumartist=New album artist".into(),
                "genre=New genre".into(),
                "year=2024".into(),
            ],
        )?;
        let item = library.query_items(&Query::all())?.remove(0);
        assert_eq!(item.extended.artists, ["New artist"]);
        assert_eq!(item.extended.album_artists, ["New album artist"]);
        assert_eq!(item.extended.genres, ["New genre"]);
        assert_eq!(
            item.extended.date,
            crate::PartialDate {
                year: Some(2024),
                month: None,
                day: None
            }
        );
        library.modify_items(
            &[id],
            &["albumartist=".into(), "genre=".into(), "year=".into()],
        )?;
        let cleared = library.query_items(&Query::all())?.remove(0);
        assert_eq!(
            cleared.extended.album_artists,
            [] as [std::string::String; 0]
        );
        assert_eq!(cleared.extended.genres, [] as [std::string::String; 0]);
        assert_eq!(cleared.extended.date, crate::PartialDate::default());
        Ok(())
    }

    #[test]
    fn modifications_reject_positions_above_retained_totals() -> Result<()> {
        for field in ["track=3", "disc=3"] {
            let metadata = ExtendedMetadata {
                track_total: Some(2),
                disc_total: Some(2),
                ..ExtendedMetadata::default()
            };
            let (library, id) = metadata_fixture(&metadata)?;
            let items = library.query_items(&Query::all())?;
            let changes = ["title=Must not persist".into(), field.into()];
            assert!(preview_modifications(&items, &changes).is_err(), "{field}");
            let result = library.modify_items(&[id], &changes);
            assert!(
                result.is_err(),
                "modification accepted a position above its total: {field}"
            );
            let item = library.query_items(&Query::all())?.remove(0);
            assert_eq!(item.title, "Title");
            assert_eq!(item.track, Some(1));
            assert_eq!(item.disc, Some(1));
        }
        Ok(())
    }

    #[test]
    fn modification_validation_is_atomic_and_typed() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("track.flac");
        std::fs::write(&path, b"audio")?;
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(OperationKind::ImportCopy, &[])?;
        let album = Album {
            id: None,
            album: "Album".into(),
            albumartist: "Artist".into(),
            year: Some(2000),
            artpath: None,
            external_id: Some(ExternalId {
                provider: "musicbrainz".into(),
                kind: "release".into(),
                value: "release".into(),
            }),
            added: Timestamp::now(),
            extended: crate::ExtendedMetadata::default(),
        };
        let item = Item {
            id: None,
            album_id: None,
            path,
            title: "Original".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            albumartist: None,
            genre: Some("Rock".into()),
            year: Some(2000),
            track: Some(1),
            disc: Some(1),
            format: AudioFormat::Flac,
            bitrate: 1,
            length: 1.0,
            file_size: Some(5),
            track_external_id: Some(ExternalId {
                provider: "musicbrainz".into(),
                kind: "recording".into(),
                value: "track".into(),
            }),
            release_external_id: Some(ExternalId {
                provider: "musicbrainz".into(),
                kind: "release".into(),
                value: "release".into(),
            }),
            added: Timestamp::now(),
            mtime: Timestamp::now(),
            singleton: false,
            extended: crate::ExtendedMetadata::default(),
        };
        library.commit_import(&operation, Some(&album), &[item])?;
        library.complete_operation(&operation)?;
        let id = library.query_items(&Query::all())?[0]
            .id
            .ok_or_else(|| Error::Query("test item has no ID".into()))?;

        let mut refreshed = library.query_items(&Query::all())?[0].clone();
        refreshed.title = "Must Not Persist".into();
        assert!(library
            .update_items(&[(id, refreshed.clone()), (id + 1, refreshed)])
            .is_err());
        assert_eq!(library.query_items(&Query::all())?[0].title, "Original");

        let mut refreshed = library.query_items(&Query::all())?[0].clone();
        refreshed.title = "Tag Update".into();
        assert_eq!(library.update_items(&[(id, refreshed)])?, 1);
        let tag_updated = &library.query_items(&Query::all())?[0];
        assert_eq!(tag_updated.track_external_id, None);
        assert!(tag_updated.release_external_id.is_some());

        assert!(library
            .modify_items(&[id], &["title=Changed".into(), "year=invalid".into()])
            .is_err());
        let unchanged = &library.query_items(&Query::all())?[0];
        assert_eq!(unchanged.title, "Tag Update");
        assert_eq!(unchanged.year, Some(2000));

        assert_eq!(
            library.modify_items(
                &[id],
                &["title=Changed".into(), "year=2024".into(), "genre=".into()]
            )?,
            1
        );
        let changed = &library.query_items(&Query::all())?[0];
        assert_eq!(changed.title, "Changed");
        assert_eq!(changed.year, Some(2024));
        assert_eq!(changed.genre, None);
        assert_eq!(changed.track_external_id, None);
        assert_eq!(changed.release_external_id, None);
        let albums = library.query_albums(None)?;
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].year, Some(2024));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_fail_closed_before_storage() {
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(std::ffi::OsStr::from_bytes(b"track-\xff.flac"));
        assert!(path_to_storage(path).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn removal_recovery_restores_a_dangling_symlink() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source-link");
        let staged = temporary.path().join("staged-link");
        let missing_target = temporary.path().join("missing-target");
        std::os::unix::fs::symlink(&missing_target, &source)?;
        let hash = journal_hash_path(&source, "symlink")?;
        let identity = file_identity(&std::fs::symlink_metadata(&source)?);
        let mut library = Library::open_in_memory()?;
        let operation = library.create_operation(
            OperationKind::RemoveDelete,
            &[JournalFile {
                source: source.clone(),
                staged: staged.clone(),
                destination: source.clone(),
                content_hash: Some(hash),
                sha256: None,
                source_identity: Some(identity.clone()),
                owned_identity: Some(identity),
                role: "symlink".into(),
                state: "prepared".into(),
            }],
        )?;
        std::fs::hard_link(&source, &staged)?;
        std::fs::remove_file(&source)?;
        library.set_file_state(&operation, 0, "quarantined")?;
        library.set_operation_state(&operation, "failed", None)?;

        let report = library.recover_pending()?;

        assert_eq!(report.unresolved, [] as [std::string::String; 0]);
        assert!(source.is_symlink());
        assert_eq!(std::fs::read_link(&source)?, missing_target);
        assert!(!staged.is_symlink());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn move_cleanup_never_treats_a_dangling_quarantine_as_absent() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source.flac");
        let operation = uuid::Uuid::new_v4().to_string();
        let quarantine = move_cleanup_path(&source, &operation, 0)?;
        symlink(temporary.path().join("missing-target"), &quarantine)?;
        let file = JournalFile {
            source,
            staged: PathBuf::new(),
            destination: temporary.path().join("destination.flac"),
            content_hash: Some("unreachable".into()),
            sha256: None,
            source_identity: Some("unreachable".into()),
            owned_identity: None,
            role: "track".into(),
            state: "finalized".into(),
        };

        assert!(cleanup_move_source(&operation, 0, &file).is_err());
        assert!(quarantine.is_symlink());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn move_cleanup_never_treats_a_dangling_source_as_missing() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source.flac");
        symlink(temporary.path().join("missing-target"), &source)?;
        let operation = uuid::Uuid::new_v4().to_string();
        let file = JournalFile {
            source: source.clone(),
            staged: PathBuf::new(),
            destination: temporary.path().join("destination.flac"),
            content_hash: Some("unreachable".into()),
            sha256: None,
            source_identity: Some("unreachable".into()),
            owned_identity: None,
            role: "track".into(),
            state: "finalized".into(),
        };

        assert!(cleanup_move_source(&operation, 0, &file).is_err());
        assert!(source.is_symlink());
        assert!(!move_cleanup_path(&source, &operation, 0)?.is_symlink());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn quarantine_restore_rejects_a_dangling_newcomer_before_rename() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source.flac");
        let staged = temporary.path().join("quarantine.flac");
        std::fs::write(&staged, b"owned bytes")?;
        symlink(temporary.path().join("missing-target"), &source)?;
        let metadata = std::fs::metadata(&staged)?;
        let digests = digest_file(&staged)?;
        let file = JournalFile {
            source: source.clone(),
            staged: staged.clone(),
            destination: source.clone(),
            content_hash: Some(digests.blake3().into()),
            sha256: Some(digests.sha256().into()),
            source_identity: Some(file_identity(&metadata)),
            owned_identity: Some(file_identity(&metadata)),
            role: "track".into(),
            state: "quarantined".into(),
        };

        assert!(matches!(
            restore_quarantined(&file),
            Err(Error::Recovery(detail)) if detail.contains("destination already exists")
        ));
        assert!(source.is_symlink());
        assert_eq!(std::fs::read(staged)?, b"owned bytes");
        Ok(())
    }
}
