//! Feedback metrics and optimization candidates (read-only).
//!
//! [`Feedback`] captures success/cost/gate-pass/overlap signals.
//! [`Feedback::optimization_candidates`] only EMITS a candidate list: it never
//! merges, retires, or mutates any registry. Applying a candidate is an
//! explicit decision outside this module.

use super::CapabilityId;

/// Per-capability observation used as evidence for a candidate.
#[derive(Clone, Debug, PartialEq)]
pub struct CapabilityStat {
    pub capability: CapabilityId,
    pub success_rate: f64,
    pub cost: f64,
    pub gate_pass_rate: f64,
}

/// Aggregate feedback signals (rates are in 0.0..=1.0).
#[derive(Clone, Debug, PartialEq)]
pub struct Feedback {
    pub success_rate: f64,
    pub cost: f64,
    pub gate_pass_rate: f64,
    pub capability_overlap: f64,
    pub capability_stats: Vec<CapabilityStat>,
}

impl Default for Feedback {
    fn default() -> Self {
        Self {
            success_rate: 0.0,
            cost: 0.0,
            gate_pass_rate: 0.0,
            capability_overlap: 0.0,
            capability_stats: Vec::new(),
        }
    }
}

/// A suggestion only. There is no `apply` method here on purpose — merging and
/// retiring are owner decisions made elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptimizationCandidate {
    Merge {
        keep: CapabilityId,
        absorb: CapabilityId,
        reason: String,
    },
    Retire {
        capability: CapabilityId,
        reason: String,
    },
}

impl Feedback {
    /// Produce optimization candidates from the observed metrics. Deterministic
    /// and side-effect-free: it borrows `&self` and returns plain data.
    pub fn optimization_candidates(&self) -> Vec<OptimizationCandidate> {
        let mut candidates = Vec::new();

        // High overlap -> suggest merging the weakest into the strongest.
        if self.capability_overlap >= 0.8 && self.capability_stats.len() >= 2 {
            let mut sorted: Vec<&CapabilityStat> = self.capability_stats.iter().collect();
            sorted.sort_by(|a, b| a.success_rate.total_cmp(&b.success_rate));
            let weak = sorted.first().expect("len >= 2");
            let strong = sorted.last().expect("len >= 2");
            candidates.push(OptimizationCandidate::Merge {
                keep: strong.capability.clone(),
                absorb: weak.capability.clone(),
                reason: format!(
                    "overlap {:.2} >= 0.80; fold weaker capability into stronger",
                    self.capability_overlap
                ),
            });
        }

        // Persistently low gate-pass or success -> suggest retirement. Never auto-applied.
        for stat in &self.capability_stats {
            if stat.gate_pass_rate < 0.5 || stat.success_rate < 0.5 {
                candidates.push(OptimizationCandidate::Retire {
                    capability: stat.capability.clone(),
                    reason: format!(
                        "gate_pass {:.2}, success {:.2} below 0.50",
                        stat.gate_pass_rate, stat.success_rate
                    ),
                });
            }
        }

        candidates
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(capability: &str, success: f64, gate: f64) -> CapabilityStat {
        CapabilityStat {
            capability: capability.to_string(),
            success_rate: success,
            cost: 1.0,
            gate_pass_rate: gate,
        }
    }

    #[test]
    fn high_overlap_yields_merge_candidate() {
        let feedback = Feedback {
            success_rate: 0.9,
            cost: 12.0,
            gate_pass_rate: 0.9,
            capability_overlap: 0.95,
            capability_stats: vec![stat("cap.a", 0.6, 0.9), stat("cap.b", 0.95, 0.95)],
        };
        let candidates = feedback.optimization_candidates();
        assert!(candidates.iter().any(|c| matches!(
            c,
            OptimizationCandidate::Merge { keep, absorb, .. }
                if keep == "cap.b" && absorb == "cap.a"
        )));
    }

    #[test]
    fn low_performers_yield_retire_candidates() {
        let feedback = Feedback {
            capability_stats: vec![stat("cap.weak", 0.2, 0.3), stat("cap.good", 0.9, 0.9)],
            ..Default::default()
        };
        let candidates = feedback.optimization_candidates();
        assert_eq!(
            candidates,
            vec![OptimizationCandidate::Retire {
                capability: "cap.weak".into(),
                reason: "gate_pass 0.30, success 0.20 below 0.50".into(),
            }]
        );
    }

    #[test]
    fn candidates_do_not_mutate_registry_or_feedback() {
        // A stand-in registry. `optimization_candidates` takes no registry at all,
        // so the compiler guarantees it cannot touch this; the assertions make
        // the read-only intent explicit and check determinism.
        let registry = vec!["cap.a".to_string(), "cap.b".to_string()];
        let before = registry.clone();
        let feedback = Feedback {
            capability_overlap: 0.9,
            capability_stats: vec![stat("cap.a", 0.3, 0.9), stat("cap.b", 0.9, 0.9)],
            ..Default::default()
        };
        let first = feedback.optimization_candidates();
        assert!(!first.is_empty());
        assert_eq!(registry, before, "registry must be untouched");
        assert_eq!(
            first,
            feedback.optimization_candidates(),
            "must be deterministic"
        );
        assert_eq!(feedback.success_rate, 0.0, "feedback must be unchanged");
    }

    #[test]
    fn empty_feedback_yields_no_candidates() {
        assert!(Feedback::default().optimization_candidates().is_empty());
    }
}
