//! Resolve journal paths and file identities before importing or deleting files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{
    file_identity, journal_entry_exists, purge_cleanup_path, recover_operation,
    verify_owned_anchored, AnchoredRoot, AuditIssue, AuditIssues, JournalFile, Library,
    PendingOperation, RetainedJournalFile,
};
use crate::{Error, Result};

/// Only the journal side of the comparison needs to fit in memory.
#[derive(Default)]
pub struct FileClaims {
    paths: HashMap<PathBuf, String>,
    identities: HashMap<String, PathBuf>,
}

impl FileClaims {
    fn insert(&mut self, path: &Path, identity: Option<&str>, operation: &str) {
        if !path.as_os_str().is_empty() {
            self.paths.insert(path.to_owned(), operation.to_owned());
            if let Some(identity) = identity {
                self.identities.insert(identity.to_owned(), path.to_owned());
            }
        }
    }

    fn lookup(&self, path: &Path, identity: Option<&str>) -> Option<(&Path, &str)> {
        let (path, operation) = self
            .paths
            .get_key_value(path)
            .or_else(|| self.paths.get_key_value(self.identities.get(identity?)?))?;
        Some((path, operation))
    }

    pub(crate) fn check_import(&self, path: &Path) -> Result<()> {
        let identity = if self.identities.is_empty() {
            None
        } else {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) => Some(file_identity(&metadata)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        };
        if self.lookup(path, identity.as_deref()).is_some() || is_temporary_name(path) {
            return Err(Error::Import(format!(
                "reserved operation file: {}. Preserve it and review the journal",
                path.display()
            )));
        }
        Ok(())
    }
}

// Recovery can acquire a file under a derived name before the next journal update.
fn is_temporary_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some((prefix, tail)) = name.rsplit_once(".rsbts-") else {
        return false;
    };
    if !prefix.is_empty() && !prefix.starts_with('.') {
        return false;
    }
    let Some((token, suffix)) = tail.rsplit_once('.') else {
        return false;
    };
    match suffix {
        "tmp" | "recovery" => token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "move" | "purge-cleanup" => {
            uuid::Uuid::parse_str(token).is_ok()
                || token.rsplit_once('-').is_some_and(|(id, ordinal)| {
                    uuid::Uuid::parse_str(id).is_ok() && ordinal.parse::<usize>().is_ok()
                })
        }
        "delete" | "tag-original" | "tag-stage" | "stage" | "purge" | "artwork-original"
        | "artwork-stage" | "path-original" | "ancillary-stage" | "art" | "art-original" => {
            uuid::Uuid::parse_str(token).is_ok()
        }
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    Retained,
    Purge,
    Other,
}

impl Library {
    // A completed removal keeps its quarantine. A pending operation also
    // reserves the source and destination until recovery finishes.
    fn visit_journal_claims(
        &self,
        except: Option<&str>,
        mut visit: impl FnMut(&Path, Option<&str>, &str, Claim) -> Result<()>,
    ) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT j.id, j.state, f.staged_path, f.owned_identity, f.source_path,
                    f.source_identity, f.destination_path, j.kind, f.role, f.ordinal
             FROM operation_journal j JOIN operation_files f ON f.operation_id = j.id
             WHERE j.id IS NOT ?1 AND (j.state != 'complete'
                OR (f.state = 'quarantined' AND j.kind != 'purge-delete'))",
        )?;
        let mut rows = statement.query([except])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let staged = PathBuf::from(row.get::<_, String>(2)?);
            let identity: Option<String> = row.get(3)?;
            let kind: String = row.get(7)?;
            let pending = row.get::<_, String>(1)? != "complete";
            let claim = if kind == "purge-delete" {
                let cleanup = purge_cleanup_path(&id, row.get(9)?, &staged)?;
                visit(&cleanup, None, &id, Claim::Purge)?;
                Claim::Purge
            } else if !pending
                && (kind == "remove-delete"
                    || (kind == "tag-write" && row.get::<_, String>(8)? == "tag-original"))
            {
                Claim::Retained
            } else {
                Claim::Other
            };
            visit(&staged, identity.as_deref(), &id, claim)?;
            if pending {
                let source = PathBuf::from(row.get::<_, String>(4)?);
                let source_identity: Option<String> = row.get(5)?;
                visit(&source, source_identity.as_deref(), &id, claim)?;
                visit(Path::new(&row.get::<_, String>(6)?), None, &id, claim)?;
            }
        }
        Ok(())
    }

    pub(crate) fn import_exclusions(&self) -> Result<FileClaims> {
        let mut claims = FileClaims::default();
        self.visit_journal_claims(None, |path, identity, id, _| {
            claims.insert(path, identity, id);
            Ok(())
        })?;
        Ok(claims)
    }

    fn visit_active_owners(
        &self,
        claims: &FileClaims,
        mut conflict: impl FnMut(&Path, &str, &str) -> Result<()>,
    ) -> Result<()> {
        if claims.paths.is_empty() {
            return Ok(());
        }
        // A managed asset remains protected even if its catalog links are damaged.
        let mut statement = self.conn.prepare(
            "SELECT id, absolute_path, entry_identity FROM assets
             WHERE managed = 1 OR id IN (SELECT asset_id FROM item_assets
                                         UNION ALL SELECT asset_id FROM album_assets)",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let path = PathBuf::from(row.get::<_, String>(1)?);
            let identity: Option<String> = row.get(2)?;
            if let Some((retained, operation)) = claims.lookup(&path, identity.as_deref()) {
                conflict(retained, &row.get::<_, String>(0)?, operation)?;
            }
        }
        Ok(())
    }

    /// Check for active owners before automatic recovery can change the journal.
    pub fn has_retained_file_conflicts(&self) -> Result<bool> {
        let mut issues = AuditIssues::default();
        self.audit_retained_ownership(&mut issues)?;
        Ok(!issues.values.is_empty())
    }

    pub(super) fn audit_retained_ownership(&self, issues: &mut AuditIssues) -> Result<()> {
        let mut claims = FileClaims::default();
        self.visit_journal_claims(None, |path, identity, id, claim| {
            if claim != Claim::Other {
                claims.insert(path, identity, id);
            }
            Ok(())
        })?;
        self.visit_active_owners(&claims, |path, asset_id, operation_id| {
            issues.push(AuditIssue::RetainedFileOwnershipConflict {
                path: path.to_owned(),
                asset_id: asset_id.to_owned(),
                operation_id: operation_id.to_owned(),
            });
            Ok(())
        })
    }

    pub(crate) fn require_unowned_retained(&self, files: &[RetainedJournalFile]) -> Result<()> {
        let mut claims = FileClaims::default();
        for entry in files {
            let file = &entry.file;
            let uncertain = match std::fs::symlink_metadata(&file.staged) {
                Ok(metadata) => {
                    file.owned_identity.as_deref() != Some(file_identity(&metadata).as_str())
                        || file.owned_identity != file.source_identity
                        || file.content_hash.as_deref().is_none_or(str::is_empty)
                        || metadata.is_symlink() != (file.role == "symlink")
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if uncertain
                || claims
                    .lookup(&file.staged, file.owned_identity.as_deref())
                    .is_some()
            {
                return Err(Error::Recovery(format!(
                    "uncertain ownership of {}. Preserve the file and review operation {}",
                    file.staged.display(),
                    entry.operation_id
                )));
            }
            claims.insert(
                &file.staged,
                file.owned_identity.as_deref(),
                &entry.operation_id,
            );
        }
        self.require_no_other_claim(&claims, None)?;
        self.require_no_active_owner(&claims)
    }

    pub(crate) fn require_unowned_purge(
        &self,
        operation: &str,
        files: &[JournalFile],
    ) -> Result<()> {
        let mut claims = FileClaims::default();
        for (ordinal, file) in files.iter().enumerate() {
            claims.insert(&file.source, file.source_identity.as_deref(), operation);
            claims.insert(&file.staged, file.owned_identity.as_deref(), operation);
            claims.insert(
                &purge_cleanup_path(operation, ordinal, &file.staged)?,
                None,
                operation,
            );
        }
        self.require_no_other_claim(&claims, Some(operation))?;
        self.require_no_active_owner(&claims)
    }

    // Compare the whole selection in one pass. An origin may claim its own
    // quarantine once. No other pending operation may depend on that entry.
    fn require_no_other_claim(&self, claims: &FileClaims, purge: Option<&str>) -> Result<()> {
        if claims.paths.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        self.visit_journal_claims(purge, |path, identity, id, claim| {
            let Some((selected, owner)) = claims.lookup(path, identity) else {
                return Ok(());
            };
            if claim == Claim::Retained
                && path == selected
                && (purge.is_some() || id == owner)
                && seen.insert(selected)
            {
                return Ok(());
            }
            Err(Error::Recovery(format!(
                "operation {id} also claims {}. Preserve the files and review the journal",
                path.display()
            )))
        })
    }

    fn require_no_active_owner(&self, claims: &FileClaims) -> Result<()> {
        if claims.paths.is_empty() {
            return Ok(());
        }
        self.visit_active_owners(claims, |path, asset, operation| {
            Err(Error::Recovery(format!(
                "retained file ownership conflict at {} with asset {asset} and operation {operation}. Preserve the files and run audit",
                path.display()
            )))
        })?;
        // A missing or inconsistent asset record does not release a catalog path.
        let mut statement = self.conn.prepare(
            "SELECT path FROM items UNION ALL SELECT artpath FROM albums WHERE artpath IS NOT NULL",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let path = PathBuf::from(row.get::<_, String>(0)?);
            if claims.paths.contains_key(&path) {
                return Err(Error::Recovery(format!(
                    "catalog still references {}. Preserve the files and run audit",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn recover_purge(&self, operation: &PendingOperation) -> Result<()> {
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if matches!(operation.state.as_str(), "db-committed" | "cleanup-pending") {
            self.require_purge_cleanup(
                &operation.id,
                operation.plan_id.as_deref(),
                &operation.files,
            )?;
        } else {
            self.require_unowned_purge(&operation.id, &operation.files)?;
        }
        recover_operation(operation)?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn require_purge_cleanup(
        &self,
        operation: &str,
        plan_id: Option<&str>,
        files: &[JournalFile],
    ) -> Result<()> {
        self.require_unowned_purge(operation, files)?;
        if verify_purge_selection(operation, files)? {
            if let Some(id) = plan_id {
                crate::remove::PurgePlan::check_cleanup(
                    self,
                    &super::PlanId::parse(id)?,
                    operation,
                    files,
                )?;
            }
        }
        Ok(())
    }
}

// Check every remaining entry before removing the first one. Cleanup then
// checks the acquired entry again under the same directory handle.
fn verify_purge_selection(operation: &str, files: &[JournalFile]) -> Result<bool> {
    let mut remaining = false;
    for (ordinal, file) in files.iter().enumerate() {
        let acquired = purge_cleanup_path(operation, ordinal, &file.staged)?;
        let path = match (
            journal_entry_exists(&file.staged)?,
            journal_entry_exists(&acquired)?,
        ) {
            (false, false) => continue,
            (true, false) => &file.staged,
            (false, true) => &acquired,
            (true, true) => {
                return Err(Error::Recovery(format!(
                    "found both {} and {}. Preserve both files for review",
                    file.staged.display(),
                    acquired.display()
                )))
            }
        };
        let parent = path
            .parent()
            .ok_or_else(|| Error::Recovery("missing purge parent".into()))?;
        verify_owned_anchored(&AnchoredRoot::open(parent)?, path, file)?;
        remaining = true;
    }
    Ok(remaining)
}
