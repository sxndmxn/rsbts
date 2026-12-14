//! Reproducible hard-negative evaluation gate for fuzzy exact-release acceptance.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const MIN_HARD_NEGATIVE_CASES: u64 = 30_000;
pub const MIN_RELEASE_GROUP_STRATA: usize = 100;
const MAX_STRATUM_FRACTION: f64 = 0.01;
const Z_95_ONE_SIDED: f64 = 1.644_853_626_951_472_2;
const AUTOACCEPT_POLICY_VERSION: u32 = 1;

/// One independently identified same-release-group, wrong-edition case.
#[derive(Debug, Clone, Serialize)]
pub struct HardNegativeCase {
    case_id: String,
    release_group_id: String,
    expected_edition_id: String,
    competing_edition_id: String,
    accepted: bool,
}

impl<'de> Deserialize<'de> for HardNegativeCase {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            case_id: String,
            release_group_id: String,
            expected_edition_id: String,
            competing_edition_id: String,
            accepted: bool,
        }

        let value = Wire::deserialize(deserializer)?;
        Self::new(
            value.case_id,
            value.release_group_id,
            value.expected_edition_id,
            value.competing_edition_id,
            value.accepted,
        )
        .map_err(serde::de::Error::custom)
    }
}

impl HardNegativeCase {
    pub fn new(
        case_id: impl Into<String>,
        release_group_id: impl Into<String>,
        expected_edition_id: impl Into<String>,
        competing_edition_id: impl Into<String>,
        accepted: bool,
    ) -> Result<Self> {
        let value = Self {
            case_id: case_id.into(),
            release_group_id: release_group_id.into(),
            expected_edition_id: expected_edition_id.into(),
            competing_edition_id: competing_edition_id.into(),
            accepted,
        };
        for (label, text) in [
            ("case ID", &value.case_id),
            ("release-group ID", &value.release_group_id),
            ("expected edition ID", &value.expected_edition_id),
            ("competing edition ID", &value.competing_edition_id),
        ] {
            if text.trim().is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
                return Err(Error::Operation(format!("invalid hard-negative {label}")));
            }
        }
        if value.expected_edition_id == value.competing_edition_id {
            return Err(Error::Operation(
                "hard-negative editions must be distinct".into(),
            ));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchingEvaluationReport {
    case_count: u64,
    accepted_count: u64,
    false_accept_count: u64,
    release_group_strata: usize,
    largest_stratum: u64,
    acceptance_coverage: f64,
    false_accept_rate: f64,
    false_accept_rate_upper_95: f64,
    independent_case_ids: bool,
    dataset_revision: String,
    matcher_revision: String,
}

impl<'de> Deserialize<'de> for MatchingEvaluationReport {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            case_count: u64,
            accepted_count: u64,
            false_accept_count: u64,
            release_group_strata: usize,
            largest_stratum: u64,
            acceptance_coverage: f64,
            false_accept_rate: f64,
            false_accept_rate_upper_95: f64,
            independent_case_ids: bool,
            dataset_revision: String,
            matcher_revision: String,
        }

        let value = Wire::deserialize(deserializer)?;
        let report = Self {
            case_count: value.case_count,
            accepted_count: value.accepted_count,
            false_accept_count: value.false_accept_count,
            release_group_strata: value.release_group_strata,
            largest_stratum: value.largest_stratum,
            acceptance_coverage: value.acceptance_coverage,
            false_accept_rate: value.false_accept_rate,
            false_accept_rate_upper_95: value.false_accept_rate_upper_95,
            independent_case_ids: value.independent_case_ids,
            dataset_revision: value.dataset_revision,
            matcher_revision: value.matcher_revision,
        };
        report.validate().map_err(serde::de::Error::custom)?;
        Ok(report)
    }
}

impl MatchingEvaluationReport {
    // Aggregate validation cannot verify the source cases or their provenance.
    fn validate(&self) -> Result<()> {
        if self.accepted_count > self.case_count
            || self.false_accept_count != self.accepted_count
            || (!self.independent_case_ids && self.case_count < 2)
        {
            return Err(Error::Operation(
                "inconsistent hard-negative evaluation counts".into(),
            ));
        }
        let strata = u64::try_from(self.release_group_strata).map_err(|_error| {
            Error::Operation("evaluation strata exceed the count range".into())
        })?;
        let valid_strata = if self.case_count == 0 {
            strata == 0 && self.largest_stratum == 0
        } else {
            strata > 0
                && strata <= self.case_count
                && self.largest_stratum >= self.case_count.div_ceil(strata)
                && self.largest_stratum <= self.case_count - strata + 1
        };
        if !valid_strata {
            return Err(Error::Operation(
                "inconsistent hard-negative evaluation strata".into(),
            ));
        }
        let denominator = self.case_count.max(1) as f64;
        for (name, actual, expected) in [
            (
                "acceptance coverage",
                self.acceptance_coverage,
                self.accepted_count as f64 / denominator,
            ),
            (
                "false accept rate",
                self.false_accept_rate,
                self.false_accept_count as f64 / denominator,
            ),
            (
                "false accept upper bound",
                self.false_accept_rate_upper_95,
                wilson_upper_95(self.false_accept_count, self.case_count),
            ),
        ] {
            // JSON round trips can change the final floating-point bit.
            let tolerance = expected.abs() * f64::EPSILON * 4.0;
            if !actual.is_finite()
                || !(0.0..=1.0).contains(&actual)
                || (actual - expected).abs() > tolerance
            {
                return Err(Error::Operation(format!(
                    "inconsistent hard-negative evaluation {name}"
                )));
            }
        }
        Ok(())
    }

    #[must_use]
    pub const fn case_count(&self) -> u64 {
        self.case_count
    }

    #[must_use]
    pub const fn false_accept_count(&self) -> u64 {
        self.false_accept_count
    }

    #[must_use]
    pub const fn acceptance_coverage(&self) -> f64 {
        self.acceptance_coverage
    }

    #[must_use]
    pub const fn false_accept_rate_upper_95(&self) -> f64 {
        self.false_accept_rate_upper_95
    }
}

/// Proof object required by any future unattended fuzzy exact-release path.
#[derive(Debug, Clone, Serialize)]
pub struct AutoacceptAttestation {
    report: MatchingEvaluationReport,
    policy_version: u32,
}

impl<'de> Deserialize<'de> for AutoacceptAttestation {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            report: MatchingEvaluationReport,
            policy_version: u32,
        }

        let value = Wire::deserialize(deserializer)?;
        if value.policy_version != AUTOACCEPT_POLICY_VERSION {
            return Err(serde::de::Error::custom(Error::Operation(format!(
                "unsupported autoaccept policy version: {}",
                value.policy_version
            ))));
        }
        Self::from_report(value.report).map_err(serde::de::Error::custom)
    }
}

impl AutoacceptAttestation {
    pub fn from_report(report: MatchingEvaluationReport) -> Result<Self> {
        let largest_fraction = report.largest_stratum as f64 / report.case_count.max(1) as f64;
        if report.matcher_revision != blake3::hash(include_bytes!("import.rs")).to_hex().as_str()
            || blake3::Hash::from_hex(&report.dataset_revision).is_err()
            || report.case_count < MIN_HARD_NEGATIVE_CASES
            || report.false_accept_count != 0
            || !report.independent_case_ids
            || report.release_group_strata < MIN_RELEASE_GROUP_STRATA
            || largest_fraction > MAX_STRATUM_FRACTION
        {
            return Err(Error::Operation(format!(
                "fuzzy exact-release autoaccept gate failed: cases={}, false accepts={}, strata={}, largest stratum {:.2}%",
                report.case_count,
                report.false_accept_count,
                report.release_group_strata,
                largest_fraction * 100.0
            )));
        }
        Ok(Self {
            report,
            policy_version: AUTOACCEPT_POLICY_VERSION,
        })
    }

    #[must_use]
    pub const fn report(&self) -> &MatchingEvaluationReport {
        &self.report
    }
}

/// Evaluate cases in one pass with memory bounded by case IDs and strata.
pub fn evaluate_hard_negatives(
    cases: impl IntoIterator<Item = HardNegativeCase>,
) -> MatchingEvaluationReport {
    let mut ids = HashSet::new();
    let mut pairs = HashSet::new();
    let mut dataset = blake3::Hasher::new();
    let mut strata = HashMap::<String, u64>::new();
    let mut case_count = 0_u64;
    let mut accepted_count = 0_u64;
    let mut false_accept_count = 0_u64;
    let mut independent = true;
    for case in cases {
        case_count = case_count.saturating_add(1);
        for field in [
            &case.case_id,
            &case.release_group_id,
            &case.expected_edition_id,
            &case.competing_edition_id,
        ] {
            dataset.update(&(field.len() as u64).to_le_bytes());
            dataset.update(field.as_bytes());
        }
        let mut pair = [case.expected_edition_id, case.competing_edition_id];
        pair.sort();
        if !pairs.insert(pair) || !ids.insert(case.case_id) {
            independent = false;
        }
        *strata.entry(case.release_group_id).or_default() += 1;
        if case.accepted {
            accepted_count = accepted_count.saturating_add(1);
            // Every case is deliberately the wrong exact edition.
            false_accept_count = false_accept_count.saturating_add(1);
        }
    }
    let coverage = accepted_count as f64 / case_count.max(1) as f64;
    let false_rate = false_accept_count as f64 / case_count.max(1) as f64;
    let upper = wilson_upper_95(false_accept_count, case_count);
    MatchingEvaluationReport {
        case_count,
        accepted_count,
        false_accept_count,
        release_group_strata: strata.len(),
        largest_stratum: strata.values().copied().max().unwrap_or(0),
        acceptance_coverage: coverage,
        false_accept_rate: false_rate,
        false_accept_rate_upper_95: upper,
        independent_case_ids: independent,
        dataset_revision: dataset.finalize().to_hex().to_string(),
        matcher_revision: blake3::hash(include_bytes!("import.rs"))
            .to_hex()
            .to_string(),
    }
}

fn wilson_upper_95(successes: u64, trials: u64) -> f64 {
    if trials == 0 {
        return 1.0;
    }
    let n = trials as f64;
    let proportion = successes as f64 / n;
    let z = Z_95_ONE_SIDED;
    let denominator = 1.0 + z * z / n;
    let center = proportion + z * z / (2.0 * n);
    let radius =
        z * ((proportion * (1.0 - proportion) / n + z * z / (4.0 * n * n)).max(0.0)).sqrt();
    ((center + radius) / denominator).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn balanced_cases() -> Result<Vec<HardNegativeCase>> {
        (0..MIN_HARD_NEGATIVE_CASES)
            .map(|index| {
                HardNegativeCase::new(
                    format!("case-{index}"),
                    format!("group-{}", index % 300),
                    format!("expected-{index}"),
                    format!("competing-{index}"),
                    false,
                )
            })
            .collect()
    }

    #[test]
    fn attestation_requires_30k_independent_balanced_zero_false_accepts() -> Result<()> {
        let report = evaluate_hard_negatives(balanced_cases()?);
        assert_eq!(report.false_accept_count(), 0);
        assert!(report.acceptance_coverage().abs() < f64::EPSILON);
        assert!(report.false_accept_rate_upper_95() < 0.000_1);
        assert!(AutoacceptAttestation::from_report(report).is_ok());
        Ok(())
    }

    #[test]
    fn one_false_accept_blocks_an_otherwise_valid_attestation() -> Result<()> {
        let mut cases = balanced_cases()?;
        cases[0].accepted = true;
        let report = evaluate_hard_negatives(cases);
        assert_eq!(report.false_accept_count(), 1);
        assert!(AutoacceptAttestation::from_report(report).is_err());
        Ok(())
    }

    #[test]
    fn duplicate_case_blocks_an_otherwise_valid_attestation() -> Result<()> {
        let mut cases = balanced_cases()?;
        let duplicate_id = cases[0].case_id.clone();
        cases[1].case_id = duplicate_id;
        let report = evaluate_hard_negatives(cases);
        assert_eq!(report.false_accept_count(), 0);
        assert!(AutoacceptAttestation::from_report(report).is_err());
        Ok(())
    }

    #[test]
    fn audit_repeated_pair_cannot_gain_independence_from_a_name() -> Result<()> {
        let mut cases = balanced_cases()?;
        cases[300]
            .expected_edition_id
            .clone_from(&"expected-0".to_owned());
        cases[300]
            .competing_edition_id
            .clone_from(&"competing-0".to_owned());
        assert!(AutoacceptAttestation::from_report(evaluate_hard_negatives(cases)).is_err());
        Ok(())
    }
}
