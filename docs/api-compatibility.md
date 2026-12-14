# Public API compatibility

`rsbts` 0.6 is a pre-1.0 Rust library and CLI. Minor releases may make
intentional breaking API changes, but patch releases preserve the documented
public API and machine-output contracts. Every intentional break requires a
minor version bump, a changelog entry, and a migration note.

## Migration from 0.5 to 0.6

Use `ImportPlanner` to scan and approve files. A serialized preview cannot authorize file changes.
Use the read-only accessors on `ApprovedAlbumPlan` to inspect the approved fields.
Build tag plans with `TagWritePlan::build`. Open a persistent library for destructive execution.
Use `verify_items` to refresh managed files.
Use `verify_selected(query, root, true)` only after you confirm ownership of each legacy file.
The `PlannedTagWrite` type keeps the original file evidence private. Inspect projected changes with `changes()`.
Rebuild old verification plans after the schema upgrade. The plan now records the managed asset revision.
Update exhaustive matches on `AuditIssue` to handle `IncompatibleCatalogLink`.
A provider set must route typed artwork through `fetch_artwork_for`. Single providers can use the default method.

## Migration from 0.4 to 0.5

The Rust API now uses `rsbts::Timestamp`, which exports `jiff::Timestamp`.
This change affects items, albums, provider jobs, fixity schedules, and retention cutoffs.
Replace `chrono::DateTime<chrono::Utc>` with `rsbts::Timestamp`.
Replace `chrono::Utc::now()` with `rsbts::Timestamp::now()`.
Use `rsbts::Timestamp::try_from(system_time)?` for file times.
Jiff rejects times outside its supported range.
Use `rsbts::format_timestamp(timestamp)` to reproduce the catalog format.
Existing catalogs keep the same schema and UTC timestamp format.

Use the `complete` field to stop a paged fixity run.
The last full page now completes the run.

## Stable commitments in 0.5

- Validated identifiers and bounded numeric domain values cannot be
  deserialized around their constructors. Construction-invariant fields are
  private and exposed through checked constructors and read-only accessors.
- Extensible public enums are `#[non_exhaustive]`; callers must include a
  wildcard arm.
- Public errors describe rsbts domains and store dependency failures as text;
  third-party error types are not compatibility contracts.
- SQLite schema upgrades are forward-only, transactional, backed up before
  migration, and refuse a database newer than the running binary.
- JSON and JSONL output is UTF-8, emits one complete JSON value per document or
  line, and uses stable kebab-case state names. New optional object fields may
  be added in a minor release. Existing fields are not silently repurposed.
- Durable plan IDs, asset IDs, root IDs, provider/entity IDs, and content
  digests are opaque. Consumers must not infer meaning from their spelling.

Provider response and configuration structs are boundary data, not trusted
canonical domain objects. They are validated before matching or mutation;
malformed, non-finite, empty, or contradictory values fail closed.

## Automated compatibility check

Pull requests run pinned `cargo-semver-checks` against the target branch. A
release is also reproduced with the exact locked dependency graph and Rust
1.89 minimum toolchain. The release process in [RELEASING.md](../RELEASING.md)
requires reviewing the generated compatibility report before tagging.

The 1.0 boundary will promote the patch-level API promise to normal Rust
semantic versioning. It will not weaken the ownership, plan/approval/execution,
no-clobber, or recovery contracts.
