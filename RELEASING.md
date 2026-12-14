# Releasing rsbts

Releases are built from an annotated `vX.Y.Z` tag by the pinned GitHub Actions
workflow. Do not publish from an uncommitted workstation tree.

The release build and strict quality checks use Rust 1.100.1.
The minimum compiler remains Rust 1.89.
Check the [audit status and dependency reviews](docs/audit-remediation.md) before release.
Keep the release on hold until the complete audit and release checks pass.

1. Confirm the version in `Cargo.toml` and `Cargo.lock`, move release notes from
   `Unreleased` into the dated changelog section, and review the public API
   report against the previous tag.
2. Run the complete local validation:

   ```bash
   cargo fmt --all -- --check
   cargo clippy --locked --all-targets --all-features -- -D warnings
   cargo test --locked --all-targets
   RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
   cargo audit --file Cargo.lock
   cargo audit --no-fetch --file benchmarks/Cargo.lock
   cargo audit --no-fetch --file fuzz/Cargo.lock
   cargo deny --locked check
   cargo deny --locked --manifest-path benchmarks/Cargo.toml --config deny.toml check
   fuzz_policy=$(mktemp)
   cat deny.toml fuzz/deny-exceptions.toml > "$fuzz_policy"
   cargo deny --locked --manifest-path fuzz/Cargo.toml --config "$fuzz_policy" check
   rm "$fuzz_policy"
   baseline=$(git describe --tags --abbrev=0 --match 'v[0-9]*')
   cargo semver-checks --baseline-rev "$baseline"
   cargo package --locked
   cargo check --locked --manifest-path fuzz/Cargo.toml --bins
   cargo check --locked --manifest-path benchmarks/Cargo.toml --release
   cargo run --locked --manifest-path benchmarks/Cargo.toml --release --quiet
   ```

3. Confirm the pull request CI, including minimum Rust, Linux/macOS/Windows,
   coverage, selected mutation, fuzz-smoke, and million-track jobs, is green.
4. Commit the final version and changelog, create an annotated tag, and push it:

   ```bash
   version=$(cargo pkgid --locked | sed 's/.*[#@]//')
   git tag -a "v$version" -m "rsbts $version"
   git push origin "v$version"
   ```

5. The release workflow builds four archives, generates CycloneDX JSON,
   SHA-256 checksums, and GitHub build-provenance attestations, then creates the
   GitHub release. Download every artifact, verify `SHA256SUMS` and its
   attestation, and smoke-test one archive before announcing the release.

Re-running a failed workflow must use the same immutable tag and source commit.
Never move a published tag or replace an existing release asset.
