//! Who answers a message, and whether the participation model decides first. These are
//! the deterministic rules; the scheduler applies them in three places:
//!
//! - ingest: [`needs_decision`] is stored with the task as `decision_required`;
//! - admission and run input: `ResponsePolicy::effective` and `ResponsePolicy::admits`
//!   (in agt-service) decide whether the agent may answer at all;
//! - admission: [`decides`] lets only a Native agent consult the decision model.
//!
//! The table test below pins what the three give together.
use crate::engine::EngineKind;

/// Explicit work, its notifications, human messages and mentions run without asking the
/// participation model; only an unmentioned message from another agent is weighed.
pub(crate) fn needs_decision(explicit_work: bool, from_human: bool, mentioned: bool) -> bool {
    !explicit_work && !from_human && !mentioned
}

/// A Harness agent has no participation model: a message it may answer, it executes.
pub(crate) fn decides(engine: EngineKind) -> bool {
    engine == EngineKind::Native
}

#[cfg(test)]
mod tests {
    use super::*;
    use agt_service::ResponsePolicy;

    #[derive(Debug, PartialEq)]
    enum Route {
        Skip,
        Decide,
        Execute,
    }

    /// Explicit work skips the policy check here: it is admitted by its own task
    /// authorization and deferred, not skipped, when the policy refuses it.
    fn route(
        policy: ResponsePolicy,
        engine: EngineKind,
        direct: bool,
        from_human: bool,
        mentioned: bool,
    ) -> Route {
        let policy = policy.effective(engine == EngineKind::Harness);
        if !policy.admits(direct, mentioned) {
            Route::Skip
        } else if needs_decision(false, from_human, mentioned) && decides(engine) {
            Route::Decide
        } else {
            Route::Execute
        }
    }

    #[test]
    fn ordinary_messages_route_as_documented() {
        use EngineKind::{Harness, Native};
        use ResponsePolicy::{All, Manual, Mentioned};
        use Route::{Decide, Execute, Skip};
        // (policy, engine, direct, from_human, mentioned) -> route
        let table = [
            // mentioned: direct chats and mentions only; an agent's direct message
            // without a mention is still weighed.
            (Mentioned, Native, true, true, false, Execute),
            (Mentioned, Native, true, false, false, Decide),
            (Mentioned, Native, true, false, true, Execute),
            (Mentioned, Native, false, true, false, Skip),
            (Mentioned, Native, false, true, true, Execute),
            (Mentioned, Native, false, false, false, Skip),
            (Mentioned, Native, false, false, true, Execute),
            // all: every message; a human's runs, an unmentioned agent's is weighed.
            (All, Native, false, true, false, Execute),
            (All, Native, false, false, false, Decide),
            (All, Native, false, false, true, Execute),
            (All, Native, true, false, false, Decide),
            // manual: nothing runs automatically.
            (Manual, Native, true, true, true, Skip),
            (Manual, Native, false, false, false, Skip),
            (Manual, Harness, true, true, true, Skip),
            // Harness: all acts as mentioned, and nothing is weighed.
            (All, Harness, false, false, false, Skip),
            (All, Harness, false, true, false, Skip),
            (All, Harness, false, false, true, Execute),
            (Mentioned, Harness, true, false, false, Execute),
            (Mentioned, Harness, false, true, true, Execute),
        ];
        for (policy, engine, direct, from_human, mentioned, expected) in table {
            assert_eq!(
                route(policy, engine, direct, from_human, mentioned),
                expected,
                "{policy:?} {engine:?} direct={direct} human={from_human} mentioned={mentioned}"
            );
        }
    }

    #[test]
    fn explicit_work_is_never_weighed() {
        for (human, mentioned) in [(false, false), (true, false), (false, true)] {
            assert!(!needs_decision(true, human, mentioned));
        }
    }
}
