use blindhunk_core::report::{Observation, RuntimeKind};
use serde_json::Value;

use super::{ProbeResult, Runtime, unavailable, unavailable_probe};
use crate::fixture::{Fixture, Source};

const KIND: RuntimeKind = RuntimeKind::TypescriptVitest;
const REASON: &str = "adapter not built";

pub struct Typescript;

impl Runtime for Typescript {
    fn kind(&self) -> RuntimeKind {
        KIND
    }

    fn run_suite(&self, _: &Fixture, production: &Source, suite: &Source) -> Observation {
        unavailable(&production.name, Some(&suite.name), KIND, REASON)
    }

    fn probe(&self, _: &Fixture, production: &Source, inputs: &[Vec<Value>]) -> ProbeResult {
        unavailable_probe(&production.name, inputs.len(), KIND, REASON)
    }
}
