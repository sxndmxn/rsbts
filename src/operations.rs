//! Durable plans and resumable provider-job state machines.

use jiff::{SignedDuration, Timestamp};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::Library;
use crate::failpoints;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct PlanId(String);

impl PlanId {
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        let id = uuid::Uuid::parse_str(&value)
            .map_err(|error| Error::Operation(format!("invalid plan ID: {error}")))?;
        Ok(Self(id.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for PlanId {
    fn default() -> Self {
        Self::new()
    }
}

impl<'de> Deserialize<'de> for PlanId {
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
pub enum PlanKind {
    Match,
    Audit,
    ProviderRefresh,
    TagProjection,
    PathProjection,
    ArtworkProjection,
    Removal,
    Purge,
    Manifest,
    BackupRestore,
    AncillaryImport,
}

impl PlanKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Audit => "audit",
            Self::ProviderRefresh => "provider-refresh",
            Self::TagProjection => "tag-projection",
            Self::PathProjection => "path-projection",
            Self::ArtworkProjection => "artwork-projection",
            Self::Removal => "removal",
            Self::Purge => "purge",
            Self::Manifest => "manifest",
            Self::BackupRestore => "backup-restore",
            Self::AncillaryImport => "ancillary-import",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum PlanState {
    Planned,
    Approved,
    Running,
    Paused,
    Complete,
    Failed,
    Cancelled,
}

impl PlanState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Approved => "approved",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "planned" => Ok(Self::Planned),
            "approved" => Ok(Self::Approved),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "complete" => Ok(Self::Complete),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(Error::Operation(format!("invalid plan state: {value}"))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DurablePlan {
    id: PlanId,
    kind: String,
    state: PlanState,
    request: serde_json::Value,
    preview: serde_json::Value,
    progress_current: u64,
    progress_total: Option<u64>,
    resume_cursor: Option<String>,
    cancel_requested: bool,
    error: Option<String>,
}

impl DurablePlan {
    #[must_use]
    pub const fn id(&self) -> &PlanId {
        &self.id
    }

    #[must_use]
    pub const fn state(&self) -> PlanState {
        self.state
    }

    pub(crate) fn require_approved(&self) -> Result<()> {
        if self.state != PlanState::Approved {
            return Err(Error::Operation(
                "plan does not match its approved request and preview".into(),
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }

    #[must_use]
    pub const fn request(&self) -> &serde_json::Value {
        &self.request
    }

    #[must_use]
    pub const fn preview(&self) -> &serde_json::Value {
        &self.preview
    }

    #[must_use]
    pub const fn progress(&self) -> (u64, Option<u64>) {
        (self.progress_current, self.progress_total)
    }

    #[must_use]
    pub fn resume_cursor(&self) -> Option<&str> {
        self.resume_cursor.as_deref()
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanEvent {
    sequence: u64,
    event_type: String,
    detail: serde_json::Value,
    created_at: Timestamp,
}

impl PlanEvent {
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    #[must_use]
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    #[must_use]
    pub const fn detail(&self) -> &serde_json::Value {
        &self.detail
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderJob {
    id: PlanId,
    provider: String,
    operation: String,
    request: serde_json::Value,
    attempt_count: u32,
}

impl ProviderJob {
    #[must_use]
    pub const fn id(&self) -> &PlanId {
        &self.id
    }

    #[must_use]
    pub const fn request(&self) -> &serde_json::Value {
        &self.request
    }
}

impl Library {
    /// Persist a preview without executing it. Approval is a separate transition.
    pub fn create_durable_plan(
        &self,
        kind: PlanKind,
        request: &serde_json::Value,
        preview: &serde_json::Value,
        progress_total: Option<u64>,
    ) -> Result<PlanId> {
        let id = PlanId::new();
        let now = crate::format_timestamp(Timestamp::now());
        let transaction = self.conn.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO durable_plans
             (id, kind, state, request_json, preview_json, progress_total,
              created_at, updated_at)
             VALUES (?1, ?2, 'planned', ?3, ?4, ?5, ?6, ?6)",
            params![
                id.as_str(),
                kind.as_str(),
                serde_json::to_string(request)?,
                serde_json::to_string(preview)?,
                progress_total,
                now
            ],
        )?;
        append_plan_event(
            &transaction,
            &id,
            "planned",
            &json!({"kind": kind.as_str(), "progress_total": progress_total}),
        )?;
        transaction.commit()?;
        failpoints::hit("db.create-durable-plan")?;
        Ok(id)
    }

    pub fn approve_durable_plan(&self, id: &PlanId) -> Result<()> {
        self.transition_plan_with_event(id, PlanState::Planned, PlanState::Approved, None)
    }

    pub(crate) fn require_saved_plan(
        &self,
        id: &PlanId,
        kind: PlanKind,
        request: &serde_json::Value,
        preview: &serde_json::Value,
    ) -> Result<DurablePlan> {
        let stored = self.durable_plan(id)?;
        if stored.kind() != kind.as_str()
            || stored.request() != request
            || stored.preview() != preview
        {
            return Err(Error::Operation(
                "plan does not match its saved request and preview".into(),
            ));
        }
        Ok(stored)
    }

    pub(crate) fn require_reviewed_plan(
        &self,
        id: &PlanId,
        kind: PlanKind,
        request: &serde_json::Value,
        preview: &serde_json::Value,
    ) -> Result<()> {
        self.require_saved_plan(id, kind, request, preview)?
            .require_approved()
    }

    pub(crate) fn require_projection_step(
        &self,
        id: &PlanId,
        asset_id: &str,
        before: &serde_json::Value,
        after: &serde_json::Value,
        evidence: &serde_json::Value,
    ) -> Result<()> {
        let (stored_before, stored_after, stored_evidence) = self
            .conn
            .query_row(
                "SELECT before_json, after_json, evidence_json
                 FROM asset_projection_steps
                 WHERE plan_id = ?1 AND asset_id = ?2 AND state = 'planned'",
                params![id.as_str(), asset_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| Error::Operation("plan has no reviewed projection step".into()))?;
        let stored_evidence: serde_json::Value = serde_json::from_str(&stored_evidence)?;
        let matching_evidence = evidence.as_object().is_some_and(|fields| {
            fields
                .iter()
                .all(|(name, value)| stored_evidence.get(name) == Some(value))
        });
        if serde_json::from_str::<serde_json::Value>(&stored_before)? != *before
            || serde_json::from_str::<serde_json::Value>(&stored_after)? != *after
            || !matching_evidence
        {
            return Err(Error::Operation(
                "projection does not match its reviewed step and source evidence".into(),
            ));
        }
        Ok(())
    }

    pub fn start_durable_plan(&self, id: &PlanId) -> Result<()> {
        self.transition_plan_with_event(id, PlanState::Approved, PlanState::Running, None)
    }

    pub fn pause_durable_plan(&self, id: &PlanId, cursor: Option<&str>) -> Result<()> {
        self.transition_plan_with_event(id, PlanState::Running, PlanState::Paused, cursor)
    }

    pub fn resume_durable_plan(&self, id: &PlanId) -> Result<()> {
        self.transition_plan_with_event(id, PlanState::Paused, PlanState::Running, None)
    }

    pub fn request_plan_cancellation(&self, id: &PlanId) -> Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE durable_plans SET cancel_requested = 1, updated_at = ?2
             WHERE id = ?1 AND state IN ('approved', 'running', 'paused')",
            params![id.as_str(), crate::format_timestamp(Timestamp::now())],
        )?;
        require_one(changed, "plan cannot be cancelled from its current state")?;
        append_plan_event(&transaction, id, "cancellation-requested", &json!({}))?;
        transaction.commit()?;
        failpoints::hit("db.plan-cancellation")
    }

    pub fn update_plan_progress(
        &self,
        id: &PlanId,
        current: u64,
        cursor: Option<&str>,
    ) -> Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE durable_plans
             SET progress_current = ?2, resume_cursor = ?3, updated_at = ?4
             WHERE id = ?1 AND state = 'running'
               AND (progress_total IS NULL OR ?2 <= progress_total)",
            params![
                id.as_str(),
                current,
                cursor,
                crate::format_timestamp(Timestamp::now())
            ],
        )?;
        require_one(changed, "invalid or stale plan progress update")?;
        append_plan_event(
            &transaction,
            id,
            "progress",
            &json!({"current": current, "cursor": cursor}),
        )?;
        transaction.commit()?;
        failpoints::hit("db.plan-progress")
    }

    pub fn finish_durable_plan(
        &self,
        id: &PlanId,
        outcome: PlanState,
        error: Option<&str>,
    ) -> Result<()> {
        if !matches!(
            outcome,
            PlanState::Complete | PlanState::Failed | PlanState::Cancelled
        ) {
            return Err(Error::Operation("plan outcome is not terminal".into()));
        }
        let transaction = self.conn.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE durable_plans
             SET state = ?2, error = ?3, updated_at = ?4, completed_at = ?4
             WHERE id = ?1 AND state IN ('approved', 'running', 'paused')",
            params![
                id.as_str(),
                outcome.as_str(),
                error,
                crate::format_timestamp(Timestamp::now())
            ],
        )?;
        require_one(changed, "plan cannot finish from its current state")?;
        append_plan_event(&transaction, id, outcome.as_str(), &json!({"error": error}))?;
        transaction.commit()?;
        failpoints::hit("db.plan-finish")
    }

    pub fn durable_plan(&self, id: &PlanId) -> Result<DurablePlan> {
        self.conn
            .query_row(
                "SELECT kind, state, request_json, preview_json, progress_current,
                        progress_total, resume_cursor, cancel_requested, error
                 FROM durable_plans WHERE id = ?1",
                [id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, u64>(4)?,
                        row.get::<_, Option<u64>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, bool>(7)?,
                        row.get::<_, Option<String>>(8)?,
                    ))
                },
            )
            .map_err(Into::into)
            .and_then(
                |(kind, state, request, preview, current, total, cursor, cancel, error)| {
                    Ok(DurablePlan {
                        id: id.clone(),
                        kind,
                        state: PlanState::parse(&state)?,
                        request: serde_json::from_str(&request)?,
                        preview: serde_json::from_str(&preview)?,
                        progress_current: current,
                        progress_total: total,
                        resume_cursor: cursor,
                        cancel_requested: cancel,
                        error,
                    })
                },
            )
    }

    /// Return the complete immutable event history in sequence order.
    pub fn plan_events(&self, id: &PlanId) -> Result<Vec<PlanEvent>> {
        self.read_plan_events(id, -1, -1)
    }

    /// Return events with sequence numbers greater than `after_sequence`.
    /// Start at sequence zero when `after_sequence` is `None`.
    /// The limit must be between 1 and 4096.
    pub fn plan_events_page(
        &self,
        id: &PlanId,
        after_sequence: Option<u64>,
        limit: u32,
    ) -> Result<Vec<PlanEvent>> {
        if limit == 0 || limit > 4096 {
            return Err(Error::Operation(
                "plan event limit must be between 1 and 4096".into(),
            ));
        }
        let after_sequence = after_sequence
            .map(i64::try_from)
            .transpose()
            .map_err(|_error| {
                Error::Operation("plan event cursor exceeds the stored sequence range".into())
            })?
            .unwrap_or(-1);
        self.read_plan_events(id, after_sequence, i64::from(limit))
    }

    fn read_plan_events(
        &self,
        id: &PlanId,
        after_sequence: i64,
        limit: i64,
    ) -> Result<Vec<PlanEvent>> {
        let mut statement = self.conn.prepare(
            "SELECT sequence, event_type, detail_json, created_at
             FROM plan_events
             WHERE plan_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
        )?;
        let rows = statement.query_map(params![id.as_str(), after_sequence, limit], |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (sequence, event_type, detail, created_at) = row?;
            Ok(PlanEvent {
                sequence,
                event_type,
                detail: serde_json::from_str(&detail)?,
                created_at: created_at.parse::<Timestamp>().map_err(|error| {
                    Error::Operation(format!("invalid stored plan-event timestamp: {error}"))
                })?,
            })
        })
        .collect()
    }

    fn transition_plan_with_event(
        &self,
        id: &PlanId,
        from: PlanState,
        to: PlanState,
        cursor: Option<&str>,
    ) -> Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        transition_plan(&transaction, id, from, to, cursor)?;
        append_plan_event(
            &transaction,
            id,
            to.as_str(),
            &json!({"from": from.as_str(), "cursor": cursor}),
        )?;
        transaction.commit()?;
        failpoints::hit("db.plan-transition")
    }

    /// Enqueue a cached provider request. Completed jobs are immutable and not rerun.
    pub fn enqueue_provider_job(
        &self,
        provider: &str,
        operation: &str,
        request: &serde_json::Value,
        available_at: Timestamp,
    ) -> Result<PlanId> {
        check_label(provider, "provider")?;
        check_label(operation, "provider operation")?;
        let request_json = serde_json::to_string(request)?;
        if let Some(existing) = self
            .conn
            .query_row(
                "SELECT id FROM provider_jobs
                 WHERE provider = ?1 AND operation = ?2 AND request_json = ?3
                   AND state IN ('queued', 'running', 'retry', 'complete')
                 ORDER BY created_at DESC LIMIT 1",
                params![provider, operation, request_json],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            return PlanId::parse(existing);
        }
        let id = PlanId::new();
        let now = crate::format_timestamp(Timestamp::now());
        self.conn.execute(
            "INSERT INTO provider_jobs
             (id, provider, operation, request_json, state, available_at,
              created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6, ?6)",
            params![
                id.as_str(),
                provider,
                operation,
                request_json,
                crate::format_timestamp(available_at),
                now
            ],
        )?;
        failpoints::hit("db.enqueue-provider-job")?;
        Ok(id)
    }

    /// Atomically claim one ready request for a provider.
    pub fn claim_provider_job(&self, provider: &str) -> Result<Option<ProviderJob>> {
        check_label(provider, "provider")?;
        let transaction = self.conn.unchecked_transaction()?;
        let ready = transaction
            .query_row(
                "SELECT id, operation, request_json, attempt_count
                 FROM provider_jobs
                 WHERE provider = ?1 AND state IN ('queued', 'retry') AND available_at <= ?2
                 ORDER BY available_at, id LIMIT 1",
                params![provider, crate::format_timestamp(Timestamp::now())],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, u32>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, operation, request, attempts)) = ready else {
            transaction.commit()?;
            return Ok(None);
        };
        let attempt_count = attempts
            .checked_add(1)
            .ok_or_else(|| Error::Operation("provider job attempt limit reached".into()))?;
        check_label(&operation, "provider operation")?;
        let job = ProviderJob {
            id: PlanId::parse(id)?,
            provider: provider.to_owned(),
            operation,
            request: serde_json::from_str(&request)?,
            attempt_count,
        };
        let changed = transaction.execute(
            "UPDATE provider_jobs
             SET state = 'running', attempt_count = ?3,
                 started_at = ?2, updated_at = ?2
             WHERE id = ?1 AND state IN ('queued', 'retry') AND attempt_count = ?4",
            params![
                job.id.as_str(),
                crate::format_timestamp(Timestamp::now()),
                job.attempt_count,
                attempts
            ],
        )?;
        require_one(changed, "provider job was claimed concurrently")?;
        transaction.commit()?;
        failpoints::hit("db.claim-provider-job")?;
        Ok(Some(job))
    }

    pub fn complete_provider_job(&self, job: &ProviderJob, snapshot_id: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE provider_jobs
             SET state = 'complete', response_snapshot_id = ?2,
                 completed_at = ?3, updated_at = ?3, last_error = NULL
             WHERE id = ?1 AND state = 'running' AND attempt_count = ?4
               AND provider = ?5 AND operation = ?6 AND request_json = ?7
               AND EXISTS (SELECT 1 FROM provider_snapshots
                           WHERE id = ?2 AND provider = ?5 AND complete = 1)",
            params![
                job.id.as_str(),
                snapshot_id,
                crate::format_timestamp(Timestamp::now()),
                job.attempt_count,
                job.provider,
                job.operation,
                serde_json::to_string(&job.request)?
            ],
        )?;
        require_one(
            changed,
            "The job or its evidence does not match the current attempt.",
        )?;
        failpoints::hit("db.complete-provider-job")
    }

    pub fn fail_provider_job(
        &self,
        job: &ProviderJob,
        detail: &str,
        retriable: bool,
    ) -> Result<()> {
        let state = if retriable { "retry" } else { "failed" };
        let delay_seconds = 2_i64.saturating_pow(job.attempt_count.min(10));
        let available = Timestamp::now() + SignedDuration::from_secs(delay_seconds);
        let changed = self.conn.execute(
            "UPDATE provider_jobs
             SET state = ?2, available_at = ?3, last_error = ?4, updated_at = ?5
             WHERE id = ?1 AND state = 'running' AND attempt_count = ?6
               AND provider = ?7 AND operation = ?8 AND request_json = ?9",
            params![
                job.id.as_str(),
                state,
                crate::format_timestamp(available),
                detail,
                crate::format_timestamp(Timestamp::now()),
                job.attempt_count,
                job.provider,
                job.operation,
                serde_json::to_string(&job.request)?
            ],
        )?;
        require_one(
            changed,
            "The job or its evidence does not match the current attempt.",
        )?;
        failpoints::hit("db.fail-provider-job")
    }

    pub(crate) fn recover_interrupted_provider_jobs(&self) -> Result<usize> {
        self.conn
            .execute(
                "UPDATE provider_jobs
                 SET state = 'retry', available_at = ?1, started_at = NULL,
                     last_error = 'interrupted while running', updated_at = ?1
                 WHERE state = 'running'",
                [crate::format_timestamp(Timestamp::now())],
            )
            .map_err(Into::into)
    }
}

fn transition_plan(
    connection: &rusqlite::Connection,
    id: &PlanId,
    from: PlanState,
    to: PlanState,
    cursor: Option<&str>,
) -> Result<()> {
    let changed = connection.execute(
        "UPDATE durable_plans SET state = ?3, resume_cursor = COALESCE(?4, resume_cursor),
         updated_at = ?5 WHERE id = ?1 AND state = ?2 AND cancel_requested = 0",
        params![
            id.as_str(),
            from.as_str(),
            to.as_str(),
            cursor,
            crate::format_timestamp(Timestamp::now())
        ],
    )?;
    require_one(changed, "invalid or stale plan transition")
}

pub(crate) fn append_plan_event(
    connection: &rusqlite::Connection,
    id: &PlanId,
    event_type: &str,
    detail: &serde_json::Value,
) -> Result<()> {
    check_label(event_type, "plan event type")?;
    connection.execute(
        "INSERT INTO plan_events (plan_id, sequence, event_type, detail_json, created_at)
         SELECT ?1, COALESCE(MAX(sequence), -1) + 1, ?2, ?3, ?4
         FROM plan_events WHERE plan_id = ?1",
        params![
            id.as_str(),
            event_type,
            serde_json::to_string(detail)?,
            crate::format_timestamp(Timestamp::now())
        ],
    )?;
    Ok(())
}

fn require_one(changed: usize, detail: &str) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Operation(detail.into()))
    }
}

fn check_label(value: &str, field: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) || value.len() > 256 {
        Err(Error::Operation(format!("invalid {field}")))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn alternate_plan_id_forms_find_the_stored_plan() -> Result<()> {
        let library = Library::open_in_memory()?;
        let id = library.create_durable_plan(PlanKind::Audit, &json!({}), &json!({}), None)?;
        let uuid = uuid::Uuid::parse_str(id.as_str())
            .map_err(|error| Error::Operation(error.to_string()))?;
        for value in [
            uuid.simple().to_string(),
            uuid.braced().to_string(),
            uuid.urn().to_string(),
            id.as_str().to_ascii_uppercase(),
        ] {
            let parsed = PlanId::parse(&value)?;
            let found = library.durable_plan(&parsed);
            assert!(found.is_ok(), "{value} missed the stored plan: {found:?}");
            assert_eq!(parsed, id);
            assert_eq!(serde_json::from_value::<PlanId>(json!(value))?, id);
        }
        Ok(())
    }

    fn exercise_transition_sequence(actions: &[u8]) -> Result<()> {
        let library = Library::open_in_memory()?;
        let id = library.create_durable_plan(
            PlanKind::Audit,
            &json!({"property": true}),
            &json!({"assets": actions.len()}),
            Some(actions.len() as u64),
        )?;
        let transitions = [
            (PlanState::Planned, PlanState::Approved),
            (PlanState::Approved, PlanState::Running),
            (PlanState::Running, PlanState::Paused),
            (PlanState::Paused, PlanState::Running),
        ];
        for (index, action) in actions.iter().enumerate() {
            let action = usize::from(action % 8);
            let before = library.durable_plan(&id)?;
            let result = match action {
                0 => library.approve_durable_plan(&id),
                1 => library.start_durable_plan(&id),
                2 => library.pause_durable_plan(&id, Some("cursor")),
                3 => library.resume_durable_plan(&id),
                4 => library.update_plan_progress(&id, index as u64, Some("cursor")),
                5 => library.request_plan_cancellation(&id),
                6 => library.finish_durable_plan(&id, PlanState::Complete, None),
                _ => library.finish_durable_plan(&id, PlanState::Failed, Some("failure")),
            };
            let after = library.durable_plan(&id)?;
            if let Some((from, to)) = transitions.get(action) {
                let allowed = before.state() == *from && !before.cancel_requested();
                if result.is_ok() != allowed || (allowed && after.state() != *to) {
                    return Err(Error::Operation(format!(
                        "action {action} violated transition {from:?} -> {to:?}: before={before:?}, after={after:?}, result={result:?}"
                    )));
                }
            }
            if result.is_err() && serde_json::to_value(&before)? != serde_json::to_value(&after)? {
                return Err(Error::Operation(format!(
                    "failed action {action} changed the saved plan"
                )));
            }
        }
        let events = library.plan_events(&id)?;
        for (sequence, event) in events.iter().enumerate() {
            if event.sequence() != sequence as u64 {
                return Err(Error::Operation(
                    "plan-event sequence is not contiguous".into(),
                ));
            }
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn arbitrary_journal_transition_sequences_remain_valid(
            actions in proptest::collection::vec(any::<u8>(), 0..128)
        ) {
            let result = exercise_transition_sequence(&actions);
            prop_assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn durable_plans_enforce_preview_approval_execution_order() -> Result<()> {
        let library = Library::open_in_memory()?;
        let id = library.create_durable_plan(
            PlanKind::Audit,
            &json!({"deep": true}),
            &json!({"assets": 10}),
            Some(10),
        )?;
        assert!(library.start_durable_plan(&id).is_err());
        library.approve_durable_plan(&id)?;
        library.start_durable_plan(&id)?;
        library.update_plan_progress(&id, 4, Some("asset-4"))?;
        library.pause_durable_plan(&id, Some("asset-4"))?;
        library.resume_durable_plan(&id)?;
        library.finish_durable_plan(&id, PlanState::Complete, None)?;
        assert_eq!(library.durable_plan(&id)?.state(), PlanState::Complete);
        Ok(())
    }

    #[test]
    fn provider_jobs_resume_without_repeating_completed_requests() -> Result<()> {
        let library = Library::open_in_memory()?;
        let request = json!({"release": "abc"});
        let id =
            library.enqueue_provider_job("test", "lookup-release", &request, Timestamp::now())?;
        let job = library
            .claim_provider_job("test")?
            .ok_or_else(|| Error::Operation("job was not claimable".into()))?;
        assert_eq!(job.id(), &id);
        assert_eq!(library.recover_interrupted_provider_jobs()?, 1);
        let resumed = library
            .claim_provider_job("test")?
            .ok_or_else(|| Error::Operation("job did not resume".into()))?;
        let snapshot = library.store_provider_snapshot(
            "test",
            "release:abc",
            None,
            &crate::catalog::DataLicense::UserOwned,
            b"{}",
            true,
        )?;
        library.complete_provider_job(&resumed, snapshot.id().as_str())?;
        assert!(library.claim_provider_job("test")?.is_none());
        assert_eq!(
            library.enqueue_provider_job("test", "lookup-release", &request, Timestamp::now())?,
            id
        );
        Ok(())
    }
}
