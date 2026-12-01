//! Search exhaustion is a normal, explicitly reported stopping condition.
//! It never substitutes for cancellation, storage failure, or failed validation.
use super::{Candidate, Spec};
use anyhow::Result;
use std::{
    fmt,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(super) struct SearchBudgetExpired(pub(super) &'static str);
impl fmt::Display for SearchBudgetExpired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Animation exploration budget expired during {}", self.0)
    }
}
impl std::error::Error for SearchBudgetExpired {}

pub(super) fn remaining(
    deadline: impl Into<Option<Instant>>,
    stage: &'static str,
) -> Result<Option<Duration>> {
    deadline
        .into()
        .map(|end| {
            end.checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| SearchBudgetExpired(stage).into())
        })
        .transpose()
}
pub(super) fn expired(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<SearchBudgetExpired>().is_some()
            || cause
                .downcast_ref::<std::io::Error>()
                .or_else(|| {
                    // ImageError does not expose this inner io::Error through source().
                    match cause.downcast_ref::<image::ImageError>() {
                        Some(image::ImageError::IoError(io)) => Some(io),
                        _ => None,
                    }
                })
                .is_some_and(|io| {
                    io.get_ref()
                        .is_some_and(|inner| inner.downcast_ref::<SearchBudgetExpired>().is_some())
                })
    })
}

/// A measured audit is the initial cost signal; completed candidates replace it.
/// The maximum observed duration and a margin admit fewer doomed tail attempts.
/// This is a scheduling estimate, never a completion-time or quality guarantee.
pub(super) fn estimate(spec: &Spec, history: &[Candidate], audit: Duration) -> Duration {
    let samples = |same_effort: bool| {
        history
            .iter()
            .filter(|candidate| {
                candidate.spec.backend == spec.backend
                    && (!same_effort || candidate.spec.effort == spec.effort)
                    && candidate.status != "budget_incomplete"
            })
            .filter_map(|candidate| Duration::try_from_secs_f64(candidate.elapsed_seconds).ok())
            .filter(|duration| !duration.is_zero())
            .max()
    };
    let observed = samples(true)
        .or_else(|| {
            samples(false).map(|duration| {
                if spec.effort.as_deref() == Some("extra") {
                    duration.mul_f64(1.5)
                } else {
                    duration
                }
            })
        })
        .unwrap_or_else(|| {
            audit
                .saturating_mul(2)
                .max(Duration::from_millis(if spec.backend == "ffmpeg" {
                    500
                } else {
                    100
                }))
        });
    observed
        .mul_f64(1.35)
        .saturating_add(Duration::from_millis(20))
}
pub(super) fn reserve(audit: Duration, budget: Duration) -> Duration {
    audit
        .div_f64(2.0)
        .saturating_add(Duration::from_millis(100))
        .min(Duration::from_secs(5))
        .min(budget.div_f64(4.0))
}
pub(super) fn admits(available: impl Into<Option<Duration>>, required: Duration) -> bool {
    available
        .into()
        .is_none_or(|available| !available.is_zero() && available >= required)
}
