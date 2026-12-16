//! Gate decision data model (G1–G6). Pure functions only — no I/O, no runtime.
//!
//! The six criteria mirror the delivery gates tracked in `STATUS.md`:
//! G1 requirement, G2 design/contract, G3 build+test, G4 code review,
//! G5 integration verification, G6 delivery. Callers observe each criterion and
//! build a [`GateReport`]; [`GateReport::decision`] folds it into a
//! [`GateDecision`] without executing anything.

/// Outcome of folding a set of gate criteria. Escalation outranks rejection,
/// which outranks approval; an empty report is explicitly `Pending`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    Approve,
    Reject { failed: Vec<String> },
    Escalate { criterion: String, reason: String },
    Pending { missing: Vec<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GateId {
    G1,
    G2,
    G3,
    G4,
    G5,
    G6,
}

impl GateId {
    pub const ALL: [GateId; 6] = [
        GateId::G1,
        GateId::G2,
        GateId::G3,
        GateId::G4,
        GateId::G5,
        GateId::G6,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            GateId::G1 => "G1",
            GateId::G2 => "G2",
            GateId::G3 => "G3",
            GateId::G4 => "G4",
            GateId::G5 => "G5",
            GateId::G6 => "G6",
        }
    }
}

/// One observed gate. `escalated` means the criterion needs a human/owner
/// decision and must never be auto-promoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateCriterion {
    pub id: GateId,
    pub passed: bool,
    pub escalated: bool,
    pub reason: String,
}

impl GateCriterion {
    pub fn pass(id: GateId) -> Self {
        Self {
            id,
            passed: true,
            escalated: false,
            reason: String::new(),
        }
    }
}

/// A collection of observed criteria. Empty means nothing has been evaluated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateReport {
    pub criteria: Vec<GateCriterion>,
}

impl GateReport {
    /// Six unevaluated criteria — a fail-closed starting point.
    pub fn default_criteria() -> Vec<GateCriterion> {
        GateId::ALL
            .iter()
            .map(|id| GateCriterion {
                id: *id,
                passed: false,
                escalated: false,
                reason: "not evaluated".to_string(),
            })
            .collect()
    }

    /// Fold observations into one decision. Pure and deterministic.
    pub fn decision(&self) -> GateDecision {
        if self.criteria.is_empty() {
            return GateDecision::Pending {
                missing: GateId::ALL
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            };
        }

        if let Some(criterion) = self.criteria.iter().find(|c| c.escalated) {
            return GateDecision::Escalate {
                criterion: criterion.id.as_str().to_string(),
                reason: criterion.reason.clone(),
            };
        }

        let failed: Vec<String> = self
            .criteria
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.id.as_str().to_string())
            .collect();
        if !failed.is_empty() {
            return GateDecision::Reject { failed };
        }

        GateDecision::Approve
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_passed_approves() {
        let report = GateReport {
            criteria: GateId::ALL
                .iter()
                .map(|id| GateCriterion::pass(*id))
                .collect(),
        };
        assert_eq!(report.decision(), GateDecision::Approve);
    }

    #[test]
    fn any_failed_rejects_and_lists_ids() {
        let mut criteria: Vec<GateCriterion> = GateId::ALL
            .iter()
            .map(|id| GateCriterion::pass(*id))
            .collect();
        criteria[2] = GateCriterion {
            id: GateId::G3,
            passed: false,
            escalated: false,
            reason: "build failed".into(),
        };
        let report = GateReport { criteria };
        assert_eq!(
            report.decision(),
            GateDecision::Reject {
                failed: vec!["G3".into()]
            }
        );
    }

    #[test]
    fn escalation_outranks_rejection() {
        let criteria = vec![
            GateCriterion {
                id: GateId::G4,
                passed: false,
                escalated: false,
                reason: "review pending".into(),
            },
            GateCriterion {
                id: GateId::G6,
                passed: false,
                escalated: true,
                reason: "needs owner".into(),
            },
        ];
        assert_eq!(
            GateReport { criteria }.decision(),
            GateDecision::Escalate {
                criterion: "G6".into(),
                reason: "needs owner".into()
            }
        );
    }

    #[test]
    fn empty_report_is_pending_with_all_gates() {
        assert_eq!(
            GateReport { criteria: vec![] }.decision(),
            GateDecision::Pending {
                missing: ["G1", "G2", "G3", "G4", "G5", "G6"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }
        );
    }

    #[test]
    fn default_criteria_cover_g1_through_g6_and_fail_closed() {
        let criteria = GateReport::default_criteria();
        assert_eq!(criteria.len(), 6);
        assert!(criteria.iter().all(|c| !c.passed));
        assert_eq!(
            GateReport { criteria }.decision(),
            GateDecision::Reject {
                failed: ["G1", "G2", "G3", "G4", "G5", "G6"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }
        );
    }
}
