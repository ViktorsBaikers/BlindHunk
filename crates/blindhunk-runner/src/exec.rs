//! `execute`: ordered refusal checks, then dispatch to the backend for the tier.

use crate::env::ci_token_present;
use crate::outcome::{Refusal, RefusalCode, RunResult};
use crate::plan::platform::{Support, support};
use crate::plan::{Arg, Context, Plan, PlanKind, Tier};
use crate::{local, oci};

fn inspect_refusal() -> Refusal {
    Refusal {
        code: RefusalCode::TierForbidsExecution,
        remedy:
            "inspect never runs project code; rerun with --tier trusted-local or --tier isolated"
                .into(),
        diagnostics: Vec::new(),
    }
}

/// First failing check wins and nothing has spawned when it does. The isolated capability check
/// belongs to the OCI backend, which refuses with `isolation_unavailable`.
fn refusal(plan: &Plan, ctx: &Context) -> Option<Refusal> {
    let refuse = |code, remedy: String, diagnostics| {
        Some(Refusal {
            code,
            remedy,
            diagnostics,
        })
    };
    if plan.tier == Tier::Inspect {
        return Some(inspect_refusal());
    }
    let program = matches!(plan.argv.first(), Some(Arg::Lit(p)) if *p == plan.mapping.program);
    if !program || plan.argv.iter().any(|a| matches!(a, Arg::FromTool(_))) {
        return refuse(
            RefusalCode::RunnerNotApproved,
            format!(
                "run only the approved runner {} with literal or work-directory arguments",
                plan.mapping.program
            ),
            Vec::new(),
        );
    }
    let prepare = plan.kind == PlanKind::Prepare;
    if (plan.untrusted_candidate || prepare) && plan.tier != Tier::Isolated {
        let mut diagnostics = Vec::new();
        if prepare {
            diagnostics.push("prepare runs only at isolated".into());
        }
        if plan.untrusted_candidate && ci_token_present(&ctx.parent_env) {
            diagnostics.push("ci_token_present".into());
        }
        return refuse(
            RefusalCode::IsolationRequired,
            "rerun with --tier isolated".into(),
            diagnostics,
        );
    }
    if support(&ctx.os, plan.tier) == Support::Unsupported {
        return refuse(
            RefusalCode::UnsupportedPlatform,
            format!(
                "run blindhunk on Linux: tier {} is unsupported on {}",
                plan.tier.as_str(),
                ctx.os
            ),
            Vec::new(),
        );
    }
    None
}

/// Runs `plan` to its end, or refuses it; the only way to run one. It cleans up on every path it
/// survives. See [`Context`] for what the caller owes it.
///
/// While a trusted-local run is on, the caller must not start a process in a new session (`setsid`):
/// the run's cleanup takes such a process for one that escaped, and kills it.
///
/// `Exited(0)` alone is not a clean run: with `skipped_inputs` the program did not see all it was
/// given, and with `refused_artifacts` not all it wrote was collected.
///
/// The tiers are not reachable past the refusal checks:
///
/// ```compile_fail,E0603
/// use blindhunk_runner::local::run;
/// ```
///
/// ```compile_fail,E0603
/// use blindhunk_runner::oci::run;
/// ```
pub fn execute(plan: &Plan, ctx: &Context) -> RunResult {
    if let Some(refusal) = refusal(plan, ctx) {
        return RunResult::refused(ctx.run_id.clone(), plan, refusal);
    }
    match plan.tier {
        Tier::TrustedLocal => local::run(plan, ctx),
        Tier::Isolated => oci::run(plan, ctx),
        Tier::Inspect => RunResult::refused(ctx.run_id.clone(), plan, inspect_refusal()),
    }
}
