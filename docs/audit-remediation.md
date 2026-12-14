# Audit remediation on 13 December 2026

The release remains on hold. This review covers all 42 findings against baseline commit `7435264`.
The implementation includes earlier corrections on `master` through `7ba1143`.
The original audit remains unchanged. Tests use temporary catalogs, synthetic files, and simulated providers.
No test uses a production music collection.

## Review by milestone

| Milestone | Findings | Review result |
|---|---|---|
| 1 | F-01 | Scans exclude journal paths. Purge and recovery reject active owners. Audit reports the conflict without deleting files. |
| 2 | F-02, F-03 | Saved plans check the catalog, asset, path, file evidence, and current metadata. Recovery preserves conflicting rewrites. |
| 2 | F-04, F-05 | Legacy paths start unverified. Adoption requires explicit approval. Verification preserves the saved root and checks registered parents. |
| 2 | F-06, F-07, F-08 | Approval binds the source, action, and destination directories. Move checks links, current ownership, and the persistent writer lock. |
| 2 | F-23, F-39 | Planning rejects reserved paths. Recovery checks links and targets separately. Staging limits permissions and preserves Linux user attributes. |
| 3 | F-09, F-12 | Text plans appear before the final prompt. A failed output stream stops the mutation. Earlier commits remain in the journal. |
| 3 | F-10, F-11 | Mutation preflight rejects empty operands. Only a missing path permits removal without a file. |
| 3 | F-28, F-42 | Previews check destinations across groups and disclose partial metadata changes. Dry runs reject write-ahead logging before opening SQLite. |
| 4 | F-13, F-14 | Restore verifies the tag manifest and payload inventory. Deep verification checks the asset revision and records observed paths. |
| 4 | F-15, F-16 | Credit edits preserve unrelated fields. Ambiguous titles and MP4 pictures block rewrites. |
| 4 | F-17, F-18 | Release identifiers distinguish editions. Metadata edits invalidate dependent identifiers and update catalog links in the same transaction. |
| 4 | F-19, F-20, F-21 | Recording, release track, and artist identifiers keep their roles. Conflicts block acceptance. Recording selection cannot assign an arbitrary edition. |
| 4 | F-22, F-27 | Scanned and provider values retain separate sources. Discogs records commit once with all claims. |
| 4 | F-25, F-26 | Migration preserves discs, standalone recordings, and valid positions. Output paths are distinct and absolute. |
| 4 | F-32, F-33, F-34 | Search and portable names share Unicode comparison. New audio hashes include format data. Read-only index checks use a disposable copy. |
| 4 | F-41 | Evaluation records data and matcher digests. Repeated edition pairs cannot establish independent evidence. Unattended fuzzy acceptance stays disabled. |
| 5 | F-24, F-29 | Only the Discogs API receives credentials. Typed artwork follows the selected provider and release. |
| 5 | F-30, F-31 | Clients bound unique identifiers before detail requests. Searches share a deadline. Scheduling checks intervals and clock arithmetic. |
| 6 | F-35, F-38 | The scale benchmark checks ownership and artwork. JSON arrays stream one row at a time. See [measurements](performance.md). |
| 6 | F-36, F-37, F-40 | All lockfiles pass the advisory and license policies. The release matrix uses native Apple runners. Checksums include the component inventory. |

## Regression evidence

The following commands reproduce the focused checks.
The initial failures used the affected code unless the table identifies a temporary change.
The corrected implementation passed every listed check.

| Command | Failure before correction |
|---|---|
| `cargo test --locked --lib import::tests::audit_` | A starting link bypassed policy. A memory catalog permitted a move. A private copy gained permissions. |
| `cargo test --locked --lib audit_editor_keeps` | Temporarily removing the final original check replaced the editor’s bytes. The first recovery implementation also discarded the staged copy. |
| `cargo test --locked --test cli migration_does_not_claim` | Ordinary library verification claimed a migrated path without explicit adoption. |
| `cargo test --locked --test cli -- empty_mutating_filters broken_output dry_run_does_not_create_wal` | Empty selections opened a catalog. Broken output permitted changes. A preview created companion files. |
| `cargo test --locked --lib audit_` | An unlisted payload and an asset substitution passed. A rate change kept the checksum. A renamed comparison counted twice. |
| `cargo test --locked --test audit_regressions historical_standalone` | The upgrade renumbered track five as track one. |
| `cargo test --locked --lib audit_provider` | The aggregate lost artwork identity and returned excess identifiers. Invalid intervals passed. Discogs retried before the requested delay. |

The interrupted HTTP response test already passed before the retry change.
The terminal check waited for each confirmation before it sent a negative answer.
It checked import, modification, tag writing, relocation, and removal.
A separate confirmed workflow completed import, query, update preview, modification, tag writing, removal, and purge.
Quick audit reported no issues after cleanup. The original file retained its bytes and permissions.

## Verification results

The locked suite passed 498 tests after milestone 2, 501 after milestone 3, 515 after milestone 4, and 520 after milestone 5.
The final suite passed 524 tests on Rust 1.89.0, 1.92.0, and 1.100.1.
Each run skipped the release benchmark. The separate release benchmark passed.
Strict Clippy passed on Rust 1.92.0 and 1.100.1.
The documentation build passed with warnings treated as errors.
The API checker classified the change from 0.5 to 0.6 as a breaking version change.
It skipped the compatibility rules for that reason. See the [migration guide](api-compatibility.md).

```bash
cargo test --locked --all-targets
cargo +1.89.0 test --locked --all-targets
cargo +stable test --locked --all-targets
cargo test --release --locked --test benchmark -- --ignored --nocapture
cargo run --locked --manifest-path benchmarks/Cargo.toml --release --quiet
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo +stable clippy --locked --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
cargo semver-checks --baseline-rev origin/master
```

## Dependency review

Codex performed the following review on 13 December 2026.
The project release maintainer owns the remaining maintenance decision.
The review used the same locked versions for the application, scale benchmark, and fuzz tests.

| Package | Review result |
|---|---|
| `rusqlite` 0.44.0 and `libsqlite3-sys` 0.41.0 | Catalog migrations, recovery, and search index tests passed with the bundled SQLite implementation. |
| `serde_json` 1.0.157 | Metadata, plan validation, and parsed listing tests passed. |
| `rustls` 0.23.49 and `rustls-webpki` 0.103.17 | The five remaining vulnerability reports cleared. Both packages declare Rust 1.71 as their minimum compiler. |
| `pin-project-lite` 0.2.17 | All locks use 0.2.19. No exception permits the withdrawn version. |
| `serde` 1.0.229 | All locks use 1.0.230. |
| `serde_core` 1.0.229 | All locks use 1.0.230. |
| `serde_derive` 1.0.229 | All locks use 1.0.230. |
| `paste` 1.0.15 | Lofty 0.24.0 still uses this unmaintained package. Cargo Audit reports RUSTSEC-2024-0436. The existing Cargo Deny exception remains. |
| `libfuzzer-sys` | The NCSA license exception applies only to the unpublished fuzz package. |

## Release decision

The review used Linux. The archive check verified all four archive names and the component inventory using disposable files.
No release artifact was published.
Repeat the complete audit before release. Resolve any remaining Critical or High findings.
Require successful hosted platform checks and a separate release review.
See [the release procedure](../RELEASING.md) for the commands.
