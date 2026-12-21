//! Trusted-local backend (stub until the process-control slice replaces it).

use crate::outcome::{Refusal, RefusalCode, RunResult};
use crate::plan::{Context, Plan};

pub fn run(plan: &Plan, ctx: &Context) -> RunResult {
    RunResult::refused(
        ctx.run_id.clone(),
        plan,
        Refusal {
            code: RefusalCode::UnsupportedPlatform,
            remedy: "run blindhunk demo --runtime native until the trusted-local backend is built"
                .into(),
            diagnostics: vec!["backend not built".into()],
        },
    )
}
