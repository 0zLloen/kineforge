//! Deterministic schedules for one immutable KFLOG session per study block.
//! The caller assigns a pseudonym and a counterbalance index. The index varies
//! across assignments that should collectively balance the condition orders.

use crate::rng::Xoshiro256pp;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const PROTOCOL_VERSION: u32 = 1;
const MAX_BLOCKS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum BlockOrderScheme {
    /// Two conditions per cycle, ordered ABBA or BAAB.
    #[cfg_attr(feature = "serde", serde(rename = "ABBA"))]
    Abba,
    /// A cyclic Latin square balances conditions across ordinal positions.
    LatinSquare,
    /// Shuffle all conditions independently for each repetition.
    Randomized,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct Preregistration {
    pub hypothesis: String,
    pub primary_metric: String,
    pub analysis_plan_sha256: String,
    pub registered_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ExperimentPlan {
    pub id: String,
    pub protocol_version: u32,
    pub prereg: Preregistration,
    /// Participant pseudonym assigned by the study.
    pub participant: String,
    /// Repeat visit/run index within the study, distinct from its blocks.
    pub session_index: u32,
    /// A hexadecimal `u64` prefixed with `0x`, as in KFLOG session headers.
    pub seed: String,
    pub block_order_scheme: BlockOrderScheme,
    /// Two ABBA assignments alternate in cohorts. Latin square assignments
    /// rotate among its rows. Randomized orders use the seed alone.
    #[cfg_attr(feature = "serde", serde(default))]
    pub counterbalance_index: u32,
    /// Stable, unique identifiers that the host maps to block configurations.
    pub conditions: Vec<String>,
    /// Optional SHA-256 fingerprints of the host settings for each condition.
    #[cfg_attr(feature = "serde", serde(default))]
    pub condition_configuration_sha256: BTreeMap<String, String>,
    /// Optional warm-up blocks, in their explicit order.
    #[cfg_attr(feature = "serde", serde(default))]
    pub warmup_conditions: Vec<String>,
    /// Number of measured cycles after all warm-up blocks.
    pub repeats: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExperimentBlock {
    /// Position in the scheduled run, including warm-up blocks, starting at zero.
    pub block_index: u32,
    pub condition_id: String,
    pub warmup: bool,
    /// Matched across the conditions in one measured cycle.
    #[cfg_attr(feature = "serde", serde(with = "hex_seed"))]
    pub simulation_seed: u64,
}

/// KFLOG `session_header.experiment` fields (DATA_SPECIFICATION.md §7).
/// `(id, participant, session_index, block_index)` identifies one block.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExperimentLink {
    pub id: String,
    pub protocol_version: u32,
    pub prereg: Preregistration,
    pub participant: String,
    pub session_index: u32,
    pub condition_id: String,
    pub block_index: u32,
    pub block_order_scheme: BlockOrderScheme,
    pub warmup: bool,
    pub deviations: Vec<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub configuration_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExperimentError {
    ProtocolVersion,
    InvalidIdentifier(&'static str),
    DuplicateCondition,
    ConditionConfiguration,
    UnknownWarmupCondition,
    ConditionCount,
    Preregistration,
    Seed,
    ScheduleLength,
}

impl fmt::Display for ExperimentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtocolVersion => write!(f, "experiment protocol version must be {PROTOCOL_VERSION}"),
            Self::InvalidIdentifier(field) => write!(
                f,
                "{field} must have 1–64 ASCII letters, numbers, underscores, or hyphens"
            ),
            Self::DuplicateCondition => f.write_str("experiment condition IDs must be unique"),
            Self::ConditionConfiguration => f.write_str("condition configuration entries must name a declared condition and a SHA-256 fingerprint"),
            Self::UnknownWarmupCondition => f.write_str("warm-up must reference a declared condition"),
            Self::ConditionCount => f.write_str("declare at least one condition, or exactly two for ABBA"),
            Self::Preregistration => f.write_str("experiment needs a hypothesis, primary metric, analysis plan SHA-256, and registration date"),
            Self::Seed => f.write_str("experiment seed must be a hexadecimal u64 prefixed with 0x"),
            Self::ScheduleLength => write!(f, "experiment needs at least one measured repetition and at most {MAX_BLOCKS} total blocks"),
        }
    }
}

impl std::error::Error for ExperimentError {}

impl ExperimentPlan {
    pub fn schedule(&self) -> Result<Vec<ExperimentBlock>, ExperimentError> {
        let (seed, len) = self.validated_seed_and_length()?;
        let mut order_rng = Xoshiro256pp::from_seed(seed);
        let mut measured_rng = order_rng;
        measured_rng.jump();
        let mut warmup_rng = measured_rng;
        warmup_rng.jump();
        let mut blocks = Vec::with_capacity(len);
        let mut push = |condition_id: &str, warmup, simulation_seed| {
            blocks.push(ExperimentBlock {
                block_index: blocks.len() as u32,
                condition_id: condition_id.into(),
                warmup,
                simulation_seed,
            });
        };
        for condition_id in &self.warmup_conditions {
            push(condition_id, true, warmup_rng.next_u64());
        }

        let mut order: Vec<_> = self.conditions.iter().map(String::as_str).collect();
        match self.block_order_scheme {
            BlockOrderScheme::Abba => {
                order_rng.shuffle(&mut order);
                if self.counterbalance_index % 2 == 1 {
                    order.swap(0, 1);
                }
                order.extend_from_within(..);
                order.swap(2, 3);
            }
            BlockOrderScheme::LatinSquare => {
                order_rng.shuffle(&mut order);
                let offset = self.counterbalance_index as usize % order.len();
                order.rotate_left(offset);
            }
            BlockOrderScheme::Randomized => {}
        }
        for _ in 0..self.repeats {
            if self.block_order_scheme == BlockOrderScheme::Randomized {
                order_rng.shuffle(&mut order);
            }
            let simulation_seed = measured_rng.next_u64();
            for condition_id in &order {
                push(condition_id, false, simulation_seed);
            }
        }
        Ok(blocks)
    }

    /// Create header metadata for a block returned by this plan's schedule.
    /// The caller can attach any protocol deviations before writing it.
    pub fn block_link(&self, block: &ExperimentBlock) -> ExperimentLink {
        ExperimentLink {
            id: self.id.clone(),
            protocol_version: self.protocol_version,
            prereg: self.prereg.clone(),
            participant: self.participant.clone(),
            session_index: self.session_index,
            condition_id: block.condition_id.clone(),
            block_index: block.block_index,
            block_order_scheme: self.block_order_scheme,
            warmup: block.warmup,
            deviations: Vec::new(),
            configuration_sha256: self
                .condition_configuration_sha256
                .get(&block.condition_id)
                .cloned(),
        }
    }

    fn validated_seed_and_length(&self) -> Result<(u64, usize), ExperimentError> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(ExperimentError::ProtocolVersion);
        }
        let valid_id = |id: &str| {
            (1..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        for (field, id) in [
            ("experiment ID", &self.id),
            ("participant ID", &self.participant),
        ] {
            if !valid_id(id) {
                return Err(ExperimentError::InvalidIdentifier(field));
            }
        }
        let abba = self.block_order_scheme == BlockOrderScheme::Abba;
        if self.conditions.is_empty() || (abba && self.conditions.len() != 2) {
            return Err(ExperimentError::ConditionCount);
        }
        let blocks_per_repeat = if abba { 4 } else { self.conditions.len() };
        let len = blocks_per_repeat
            .checked_mul(self.repeats as usize)
            .and_then(|len| len.checked_add(self.warmup_conditions.len()))
            .filter(|&len| self.repeats > 0 && len <= MAX_BLOCKS)
            .ok_or(ExperimentError::ScheduleLength)?;
        let mut unique = BTreeSet::new();
        for id in &self.conditions {
            if !valid_id(id) {
                return Err(ExperimentError::InvalidIdentifier("condition ID"));
            }
            if !unique.insert(id) {
                return Err(ExperimentError::DuplicateCondition);
            }
        }
        if self.warmup_conditions.iter().any(|id| !unique.contains(id)) {
            return Err(ExperimentError::UnknownWarmupCondition);
        }
        if self
            .condition_configuration_sha256
            .iter()
            .any(|(id, hash)| {
                !unique.contains(id)
                    || hash.len() != 64
                    || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(ExperimentError::ConditionConfiguration);
        }
        let prereg = &self.prereg;
        if prereg.hypothesis.trim().is_empty()
            || prereg.primary_metric.trim().is_empty()
            || prereg.registered_at.trim().is_empty()
            || prereg.analysis_plan_sha256.len() != 64
            || !prereg
                .analysis_plan_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(ExperimentError::Preregistration);
        }
        let seed = parse_seed(&self.seed).ok_or(ExperimentError::Seed)?;
        Ok((seed, len))
    }
}

fn parse_seed(seed: &str) -> Option<u64> {
    let digits = seed.strip_prefix("0x")?;
    if (1..=16).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        u64::from_str_radix(digits, 16).ok()
    } else {
        None
    }
}

#[cfg(feature = "serde")]
mod hex_seed {
    use super::{ExperimentError, parse_seed};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(seed: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("0x{seed:016x}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_seed(&text).ok_or_else(|| D::Error::custom(ExperimentError::Seed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Fnv;

    fn plan(scheme: BlockOrderScheme) -> ExperimentPlan {
        let conditions = if scheme == BlockOrderScheme::Abba {
            ["A", "B"].as_slice()
        } else {
            ["A", "B", "C"].as_slice()
        };
        ExperimentPlan {
            id: "flick-accuracy".into(),
            protocol_version: PROTOCOL_VERSION,
            prereg: Preregistration {
                hypothesis: "Sensitivity affects first-shot error.".into(),
                primary_metric: "endpoint_error_rad".into(),
                analysis_plan_sha256: "9a".repeat(32),
                registered_at: "2026-12-11".into(),
            },
            participant: "p-7f3a".into(),
            session_index: 2,
            seed: "0x5eed0001".into(),
            block_order_scheme: scheme,
            counterbalance_index: 0,
            conditions: conditions.iter().map(|&id| id.into()).collect(),
            condition_configuration_sha256: BTreeMap::new(),
            warmup_conditions: vec!["B".into()],
            repeats: 2,
        }
    }

    #[test]
    fn abba_cycles_are_mirrored_across_assignments() {
        let mut p = plan(BlockOrderScheme::Abba);
        let original = p.schedule().unwrap();
        assert!(original[0].warmup);
        let cycle = &original[1..5];
        assert_eq!(cycle[0].condition_id, cycle[3].condition_id);
        assert_eq!(cycle[1].condition_id, cycle[2].condition_id);
        assert_ne!(cycle[0].condition_id, cycle[1].condition_id);
        assert!(
            cycle
                .iter()
                .all(|b| b.simulation_seed == cycle[0].simulation_seed)
        );
        assert_ne!(original[5].simulation_seed, cycle[0].simulation_seed);

        p.counterbalance_index = 1;
        let mirror = p.schedule().unwrap();
        for (left, right) in original[1..].iter().zip(&mirror[1..]) {
            assert_ne!(left.condition_id, right.condition_id);
            assert_eq!(left.simulation_seed, right.simulation_seed);
        }
        p.warmup_conditions.clear();
        let without_warmup = p.schedule().unwrap();
        assert_eq!(without_warmup[0].simulation_seed, mirror[1].simulation_seed);
        assert_eq!(
            p.block_link(&without_warmup[0]).condition_id,
            without_warmup[0].condition_id
        );
        assert_eq!(p.block_link(&without_warmup[0]).block_index, 0);
        assert_eq!(p.block_link(&without_warmup[0]).session_index, 2);
        assert!(p.block_link(&original[0]).warmup);
    }

    #[test]
    fn every_latin_row_and_column_contains_each_condition() {
        let mut p = plan(BlockOrderScheme::LatinSquare);
        p.warmup_conditions.clear();
        p.repeats = 1;
        let expected = BTreeSet::from(["A", "B", "C"]);
        let rows: Vec<_> = (0..3)
            .map(|index| {
                p.counterbalance_index = index;
                p.schedule().unwrap()
            })
            .collect();
        for index in 0..3 {
            let row = rows[index]
                .iter()
                .map(|b| b.condition_id.as_str())
                .collect();
            let col = rows
                .iter()
                .map(|r| r[index].condition_id.as_str())
                .collect();
            assert_eq!(expected, row);
            assert_eq!(expected, col);
        }
    }

    #[test]
    fn rejects_invalid_and_unbounded_plans() {
        let mut p = plan(BlockOrderScheme::Abba);
        p.protocol_version = 2;
        assert_eq!(p.schedule(), Err(ExperimentError::ProtocolVersion));
        p.protocol_version = PROTOCOL_VERSION;
        p.repeats = u32::MAX;
        assert_eq!(p.schedule(), Err(ExperimentError::ScheduleLength));
        p.repeats = 1;
        p.conditions[0] = "../A".into();
        assert_eq!(
            p.schedule(),
            Err(ExperimentError::InvalidIdentifier("condition ID"))
        );
        p.conditions[0] = "B".into();
        assert_eq!(p.schedule(), Err(ExperimentError::DuplicateCondition));
        p.conditions[0] = "A".into();
        p.warmup_conditions.push("C".into());
        assert_eq!(p.schedule(), Err(ExperimentError::UnknownWarmupCondition));
        p.warmup_conditions.clear();
        p.prereg.analysis_plan_sha256.clear();
        assert_eq!(p.schedule(), Err(ExperimentError::Preregistration));
        p.prereg.analysis_plan_sha256 = "f0".repeat(32);
        p.seed = "0x+1".into();
        assert_eq!(p.schedule(), Err(ExperimentError::Seed));
    }

    #[test]
    fn seeded_schedule_hashes() {
        let hash = |scheme| {
            let mut h = Fnv::new();
            let mut p = plan(scheme);
            p.counterbalance_index = 1;
            let blocks = p.schedule().unwrap();
            h.u64(blocks.len() as u64);
            for b in blocks {
                h.u32(b.block_index);
                h.u64(b.condition_id.len() as u64);
                h.bytes(b.condition_id.as_bytes());
                h.bool(b.warmup);
                h.u64(b.simulation_seed);
            }
            h.0
        };
        let actual = [
            BlockOrderScheme::Abba,
            BlockOrderScheme::LatinSquare,
            BlockOrderScheme::Randomized,
        ]
        .map(hash);
        // Cross-checked with independent SplitMix64, xoshiro and FNV-1a code.
        assert_eq!(
            actual,
            [
                0x8181_2e4c_6603_3ea8,
                0xbc17_7f69_2085_4244,
                0x469d_168f_96fa_e62c,
            ]
        );
    }
}
