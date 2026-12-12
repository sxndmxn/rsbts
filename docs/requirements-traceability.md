# Requirements traceability

This index links [the requirements](./media-library-requirements.md) to code and tests.
Each entry identifies evidence for the specified behavior.
Partial coverage identifies a known limit.
The release gates still apply to all entries.

The complete verification command is `cargo test --locked --all-targets`.
Supply-chain, compatibility, coverage, mutation, fuzz, cross-platform, and
million-track gates are defined in `.github/workflows/rust.yml`; the release
artifact gates are in `.github/workflows/release.yml`.

| Requirement | Status | Implementation | Verification |
|---|---|---|---|
| SAF-001 | Evidence | `src/lease.rs`, lease acquisition in `src/db.rs` | lease contention and pre-I/O writer tests |
| SAF-002 | Evidence | `src/asset.rs`, migration 005, `src/db.rs` | asset migration, verification, and ownership tests |
| SAF-003 | Evidence | `src/asset.rs`, migration 005, `src/db.rs` | asset migration, verification, and ownership tests |
| SAF-004 | Evidence | `src/asset.rs`, migration 005, `src/db.rs` | asset migration, verification, and ownership tests |
| SAF-005 | Evidence | `src/asset.rs`, migration 005, `src/db.rs` | asset migration, verification, and ownership tests |
| SAF-006 | Evidence | `src/fsops.rs`, `src/import.rs`, `src/remove.rs` | symlink/dangling/newcomer/no-clobber race tests |
| SAF-007 | Evidence | `src/fsops.rs`, `src/import.rs`, `src/remove.rs` | symlink/dangling/newcomer/no-clobber race tests |
| SAF-008 | Evidence | `src/fsops.rs`, `src/import.rs`, `src/remove.rs` | symlink/dangling/newcomer/no-clobber race tests |
| SAF-009 | Evidence | `src/fsops.rs`, `src/import.rs`, `src/remove.rs` | symlink/dangling/newcomer/no-clobber race tests |
| SAF-010 | Evidence | typed journals across executors and migrations 005–009 | injected failures and repeated recovery at tested boundaries |
| SAF-011 | Partial | typed journals across executors and migrations 005–009 | Repeated recovery tests cover the instrumented boundaries. |
| SAF-012 | Evidence | typed journals across executors and migrations 005–009 | injected failures and repeated recovery at tested boundaries |
| SAF-013 | Evidence | `src/remove.rs` quarantine and explicit purge plans | removal, retention, purge, and purge-recovery tests |
| SAF-014 | Evidence | read-only CLI preflight and shared planners in `src/cli.rs` | CLI dry-run filesystem/database snapshot tests |
| SAF-015 | Evidence | read-only CLI preflight and shared import selection policy in `src/cli.rs` | CLI dry-run snapshots plus identical dry-run/confirmed decision tests |
| SAF-016 | Evidence | execution-boundary revalidation in import/remove/projection executors | source/destination replacement and rollback tests |
| SAF-017 | Evidence | execution-boundary revalidation in import/remove/projection executors | source/destination replacement and rollback tests |
| SAF-018 | Evidence | execution-boundary revalidation in import/remove/projection executors | source/destination replacement and rollback tests |
| AUD-001 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-002 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-003 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-004 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-005 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-006 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-007 | Evidence | `src/db.rs`, `src/asset.rs`, `src/ancillary.rs` | bounded quick-audit and asset-state tests |
| AUD-008 | Evidence | `src/fixity.rs`, durable plans/events | paged resume/cancel/progress CLI and unit tests |
| AUD-009 | Evidence | `src/preservation.rs` | SHA-256, BagIt, verification, and restore tests |
| AUD-010 | Evidence | `src/preservation.rs` | SHA-256, BagIt, verification, and restore tests |
| AUD-011 | Evidence | fixity schedules/history in `src/fixity.rs` and migration 008 | schedule, due-run, result-history tests |
| CAT-001 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-002 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-003 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-004 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-005 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-006 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-007 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-008 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-009 | Partial | `src/catalog.rs` and `src/provider_policy.rs` | Snapshot provenance and Discogs dump tests cover stored responses. Online import does not archive every response. |
| CAT-010 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-011 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-012 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-013 | Evidence | `src/catalog.rs` and migration 006 | entity, claim, snapshot, resolution, lock, and refresh tests |
| CAT-014 | Evidence | `src/ancillary.rs` and migration 009 | bounded scan/import/recovery tests for related assets |
| CAT-015 | Evidence | normalized entity/link/segment schema in migration 006 | multidisc, compilation, role, and segment model tests |
| MAT-001 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs`, unattended policy in `src/cli.rs` | fuzzy review-required abstention and explicit existing-tag selection tests |
| MAT-002 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs`, unattended policy in `src/cli.rs` | incomplete-result gate and unattended skip tests |
| MAT-003 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | single-search-candidate abstention and direct embedded-ID uniqueness tests |
| MAT-004 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-005 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-006 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-007 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-008 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-009 | Evidence | `src/import.rs`, `src/provider.rs`, `src/provider_policy.rs` | matching gates, direct-ID, structural-track, lock, and abstention tests |
| MAT-010 | Evidence | `src/cli.rs` and `src/import.rs` | The match review test checks field differences, incomplete results, and rejection reasons for the second candidate. |
| MAT-011 | Partial | `src/catalog.rs` | The manual lock test checks evidence, revocation, and replacement. Interactive import does not create these locks. |
| MAT-012 | Partial | `src/matching_eval.rs` | Synthetic cases test the gate. Fuzzy acceptance stays disabled until independent evaluation passes. |
| MAT-013 | Evidence | `src/matching_eval.rs` | 30,000 hard-negative attestation and calibrated-report tests |
| PRO-001 | Evidence | `src/provider.rs`, `src/providers.rs`, `src/musicbrainz.rs`, `src/operations.rs`, `src/catalog.rs` | mock provider completeness/direct-ID/queue/snapshot tests |
| PRO-002 | Evidence | `src/provider.rs`, `src/providers.rs`, `src/musicbrainz.rs`, `src/operations.rs`, `src/catalog.rs` | mock provider completeness/direct-ID/queue/snapshot tests |
| PRO-003 | Partial | `src/operations.rs`, `src/musicbrainz.rs`, `src/catalog.rs` | The queue tests cover retries and completed jobs. Each online adapter controls its own requests. |
| PRO-004 | Evidence | `src/provider.rs`, `src/providers.rs`, `src/musicbrainz.rs`, `src/operations.rs`, `src/catalog.rs` | mock provider completeness/direct-ID/queue/snapshot tests |
| PRO-005 | Evidence | `src/provider.rs`, `src/providers.rs`, `src/musicbrainz.rs`, `src/operations.rs`, `src/catalog.rs` | mock provider completeness/direct-ID/queue/snapshot tests |
| PRO-006 | Evidence | `src/discogs.rs`, lossless/import-license types in `src/provider_policy.rs` | Discogs response, shape, genre/style, and license-policy tests |
| PRO-007 | Evidence | `src/discogs.rs`, lossless/import-license types in `src/provider_policy.rs` | Discogs response, shape, genre/style, and license-policy tests |
| PRO-008 | Evidence | `src/discogs.rs`, lossless/import-license types in `src/provider_policy.rs` | Discogs response, shape, genre/style, and license-policy tests |
| PRO-009 | Evidence | typed AcoustID recording evidence in `src/provider_policy.rs` | scope-enforcement and deserialization tests |
| PRO-010 | Evidence | curation provenance and lawful-ingest policy in `src/provider_policy.rs` | source-policy, rating-boundary, and prohibition tests |
| PRO-011 | Evidence | curation provenance and lawful-ingest policy in `src/provider_policy.rs` | source-policy, rating-boundary, and prohibition tests |
| PRO-012 | Evidence | curation provenance and lawful-ingest policy in `src/provider_policy.rs` | source-policy, rating-boundary, and prohibition tests |
| TAG-001 | Evidence | `src/media.rs` and capability matrix v2 | content-probe, opaque fallback, and 13-tuple matrix tests |
| TAG-002 | Evidence | `src/media.rs` and capability matrix v2 | content-probe, opaque fallback, and 13-tuple matrix tests |
| TAG-003 | Evidence | `src/media.rs` and capability matrix v2 | content-probe, opaque fallback, and 13-tuple matrix tests |
| TAG-004 | Evidence | `src/media.rs` and capability matrix v2 | content-probe, opaque fallback, and 13-tuple matrix tests |
| TAG-005 | Partial | `src/media.rs`, `src/ancillary.rs`, `src/import.rs` | Ancillary import retains unknown files. The audio scanner reports unreadable formats. |
| TAG-006 | Evidence | `src/tags.rs` and `docs/tag-capabilities.md` | four-profile golden multivalue/artwork/unknown-data tests |
| TAG-007 | Evidence | `src/tags.rs` and `docs/tag-capabilities.md` | four-profile golden multivalue/artwork/unknown-data tests |
| TAG-008 | Evidence | `src/tags.rs` and `docs/tag-capabilities.md` | four-profile golden multivalue/artwork/unknown-data tests |
| TAG-009 | Evidence | `src/tags.rs` and `docs/tag-capabilities.md` | four-profile golden multivalue/artwork/unknown-data tests |
| TAG-010 | Evidence | `src/tag_projection.rs` | temp/sync/reread/essence/no-clobber failpoint tests |
| TAG-011 | Evidence | `src/tag_projection.rs` | temp/sync/reread/essence/no-clobber failpoint tests |
| TAG-012 | Evidence | `src/tag_projection.rs` | temp/sync/reread/essence/no-clobber failpoint tests |
| TAG-013 | Evidence | real fixtures in `tests/fixtures/formats` | `every_advertised_tuple_has_a_golden_native_round_trip` |
| ART-001 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-002 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-003 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-004 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-005 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-006 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-007 | Evidence | `src/artwork.rs`, provider artwork provenance | bounded decode, roles, content-addressing, deterministic ICC-sRGB tests |
| ART-008 | Evidence | `src/artwork_projection.rs` | embedded/external replace/remove and exhaustive recovery-boundary tests |
| ART-009 | Evidence | `src/artwork_projection.rs` | embedded/external replace/remove and exhaustive recovery-boundary tests |
| NAM-001 | Evidence | `src/roots.rs`, migration 005 | root registration, capability, state, and relative-identity tests |
| NAM-002 | Evidence | `src/roots.rs`, migration 005 | root registration, capability, state, and relative-identity tests |
| NAM-003 | Partial | `src/naming.rs`, `src/pathformat.rs` | The edition signature helper has tests. The default template uses the album title. |
| NAM-004 | Evidence | `src/naming.rs`, `src/pathformat.rs` | Unicode, reserved-name, grapheme, collision, edition-profile property tests |
| NAM-005 | Partial | `src/naming.rs`, `src/pathformat.rs` | The naming helper has tests. File plans reject collisions without automatic suffixes. |
| NAM-006 | Partial | `src/naming.rs`, `src/pathformat.rs` | Portable collision keys use full case folding. SQLite search does not apply it to all text. |
| NAM-007 | Evidence | `src/naming.rs`, `src/pathformat.rs` | Unicode, reserved-name, grapheme, collision, edition-profile property tests |
| NAM-008 | Evidence | `src/naming.rs`, `src/pathformat.rs` | Unicode, reserved-name, grapheme, collision, edition-profile property tests |
| NAM-009 | Evidence | `src/path_projection.rs` | preview/approve/execute and recovery tests |
| NAM-010 | Evidence | root capability gates and `src/fsops.rs` platform backend | unsupported-platform rejection and capability tests |
| OPS-001 | Evidence | snapshot/read-only/current-schema opens in `src/db.rs` and CLI | dry-run no-copy/no-recovery tests |
| OPS-002 | Partial | bounded query/keyset/fixity/integrity APIs in `src/db.rs`, `src/query.rs`, `src/fixity.rs` | Query limits and fixity pages bound routine reads. Import retains the selected batch in memory. |
| OPS-003 | Evidence | bounded query/keyset/fixity/integrity APIs in `src/db.rs`, `src/query.rs`, `src/fixity.rs` | limit, pagination, cancellation, and explicit-integrity tests |
| OPS-004 | Evidence | bounded query/keyset/fixity/integrity APIs in `src/db.rs`, `src/query.rs`, `src/fixity.rs` | limit, pagination, cancellation, and explicit-integrity tests |
| OPS-005 | Evidence | `benchmarks/` release benchmark | million-track threshold-enforcing benchmark |
| OPS-006 | Evidence | durable plan cursors/events/jobs in `src/fixity.rs` and `src/operations.rs` | resume/cancel and provider retry tests |
| OPS-007 | Evidence | durable plan cursors/events/jobs in `src/fixity.rs` and `src/operations.rs` | resume/cancel and provider retry tests |
| OPS-008 | Partial | SQLite settings in `src/db.rs`, indexes in migrations 005 and 006 | The workloads measure the current settings. The repository has no comparison of journal modes. |
| OPS-009 | Evidence | `src/migrations/004_asset_ownership.sql` (schema version 5) | The migration drops `idx_items_path`. The unique path constraint remains. |
| OPS-010 | Evidence | `docs/performance.md` and `benchmarks/` | published 30-sample p95 methodology and reference result |
| CLI-001 | Evidence | command orchestration and explicit `--existing-tags` selection in `src/cli.rs`/`src/main.rs` | plan/approve/run workflows and unattended selection-policy tests |
| CLI-002 | Evidence | mutating-query preflight in `src/cli.rs` | empty/malformed query no-database tests |
| CLI-003 | Evidence | global `--output text|json|jsonl` and bounded emitters | parseable machine-output integration tests |
| CLI-004 | Partial | `src/operations.rs`, `src/fixity.rs` | Fixity supports cancellation and resume. Support differs by command. |
| API-001 | Partial | validated ID, confidence, date, rating, plan/root/schedule/fingerprint newtypes | Constructor tests cover selected types. Public provider data still requires validation at use. |
| API-002 | Partial | private invariant-bearing fields plus checked accessors | Tests cover checked constructors. Some public structures still permit direct changes. |
| API-003 | Evidence | `#[non_exhaustive]` public extensible enums/errors | strict Clippy/docs build and public-API audit |
| API-004 | Evidence | rsbts-owned string error payloads in `src/lib.rs` | dependency-error conversion tests and semver check |
| API-005 | Evidence | `docs/api-compatibility.md`, changelog, semver CI | pinned `cargo-semver-checks` gate |
| ENG-001 | Partial | failpoint framework and all journaled executors | Tests inject faults at selected operations. They do not establish coverage of every system call. |
| ENG-002 | Evidence | failpoint framework and all journaled executors | mutation/sync/commit, writer-contention, race, ENOSPC, permission tests |
| ENG-003 | Evidence | failpoint framework and all journaled executors | mutation/sync/commit, writer-contention, race, ENOSPC, permission tests |
| ENG-004 | Evidence | 13 real format fixtures and matrix-v2 golden test | all profiles and preservation assertions |
| ENG-005 | Evidence | proptest suites and `fuzz/` targets | parser/path/matching/journal property tests and pinned fuzz smoke |
| ENG-006 | Evidence | `.github/workflows/rust.yml` OS matrix and full Rust 1.89 job | hosted Rust 1.89 and Linux/macOS/Windows test suites |
| ENG-007 | Evidence | SHA-pinned GitHub Actions and pinned tool versions | actionlint validation and workflow review |
| ENG-008 | Evidence | `.github/workflows/release.yml`, `CHANGELOG.md`, `RELEASING.md` | archive and SBOM checksums, CycloneDX, attestations, validation instructions |
| ENG-009 | Evidence | pinned `cargo-semver-checks` quality gate | baseline public-API compatibility run |
| ENG-010 | Evidence | `deny.toml` and pinned cargo-deny job | advisory/license/source/ban check |
| ENG-011 | Evidence | 75% safety-core line gate and selected mutation gate | CI coverage report and three mutation test results |
| ENG-012 | Evidence | mock/fixture-only provider tests | test suite contains no live public-service dependency |
