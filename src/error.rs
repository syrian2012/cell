//! Step-tagged errors: every startup failure names its step S1..S20 (the steps are listed in `up.rs`).

use std::fmt::Display;

pub trait StepContext<T> {
    fn step(self, step: u8, what: impl Display) -> anyhow::Result<T>;
}

impl<T, E> StepContext<T> for Result<T, E>
where
    E: Into<anyhow::Error>,
{
    fn step(self, step: u8, what: impl Display) -> anyhow::Result<T> {
        self.map_err(|e| e.into().context(format!("S{step}: {what}")))
    }
}

/// Build a step-tagged error without an underlying cause.
pub fn step_err(step: u8, what: impl Display) -> anyhow::Error {
    anyhow::anyhow!("S{step}: {what}")
}
