//! V1 Python/Monty code-mode runtime: persistent worker per session, generated SDK bindings, execution limits, and cancellation (ADR 0003/0017).

#[cfg(test)]
mod adr0054_tests;

pub mod limits;
pub mod protocol;
pub mod sdk;
pub mod worker;

pub use sdk::{GeneratedSdk, generate_sdk};
pub use worker::{
    MontyRuntime, MontyRuntimeConfig, PauseGuard, ProgramClock, ResetSink, RuntimeInitError,
};
