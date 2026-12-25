//! Validated program resource and control-message limits.
//!
//! The runtime enforces these limits itself and also passes the worker memory
//! limit to Monty. Ceilings mirror the user-facing configuration schema so a
//! validated configuration can always be handed to the runtime.

use std::time::Duration;

use harutal_core::tools::{DEFAULT_PROGRAM_TIMEOUT_MS, MAX_PROGRAM_TIMEOUT_MS, RunLimits, RunSpec};
use thiserror::Error;

/// Default combined program logs and result byte cap (64 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Ceiling for the combined program logs and result byte cap (1 GiB).
pub const MAX_OUTPUT_BYTES_CEILING: u64 = 1_073_741_824;

/// Default worker memory cap in mebibytes (512 MiB).
pub const DEFAULT_MAX_MEMORY_MB: u64 = 512;

/// Ceiling for the worker memory cap in mebibytes (64 GiB).
pub const MAX_MEMORY_MB_CEILING: u64 = 65_536;

/// Default maximum host tool calls per program.
pub const DEFAULT_MAX_TOOL_CALLS: u32 = 2_048;

/// Ceiling for host tool calls per program.
pub const MAX_TOOL_CALLS_CEILING: u32 = 1_000_000;

/// Maximum bytes in one binding request or response control message (16 MiB).
pub const MAX_CONTROL_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Default program timeout (300 seconds).
#[must_use]
pub const fn default_program_timeout() -> Duration {
    Duration::from_millis(DEFAULT_PROGRAM_TIMEOUT_MS)
}

/// Maximum program timeout (600 seconds).
#[must_use]
pub const fn max_program_timeout() -> Duration {
    Duration::from_millis(MAX_PROGRAM_TIMEOUT_MS)
}

/// A validation failure for program limits or a control message.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LimitsError {
    /// The requested program timeout is zero.
    #[error("program timeout must be greater than 0 ms")]
    ZeroTimeout,
    /// The requested program timeout exceeds the hard ceiling.
    #[error("program timeout {0} ms exceeds the {MAX_PROGRAM_TIMEOUT_MS} ms ceiling")]
    TimeoutTooLarge(u64),
    /// The output byte cap is zero or above its ceiling.
    #[error("max output bytes {0} must be in 1..={MAX_OUTPUT_BYTES_CEILING}")]
    OutputBytesOutOfRange(u64),
    /// The worker memory cap is zero or above its ceiling.
    #[error("max memory {0} MiB must be in 1..={MAX_MEMORY_MB_CEILING}")]
    MemoryOutOfRange(u64),
    /// The tool-call cap is zero or above its ceiling.
    #[error("max tool calls {0} must be in 1..={MAX_TOOL_CALLS_CEILING}")]
    ToolCallsOutOfRange(u32),
    /// One control message exceeds its byte cap.
    #[error("control message of {actual} bytes exceeds the {limit} byte limit")]
    ControlMessageTooLarge {
        /// Actual encoded size in bytes.
        actual: u64,
        /// Configured limit in bytes.
        limit: u64,
    },
}

/// Validated limits for one program run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedLimits {
    /// Wall-clock program timeout, excluding approval waits.
    pub timeout: Duration,
    /// Combined logs and result byte cap.
    pub max_output_bytes: u64,
    /// Worker memory cap in mebibytes.
    pub max_memory_mb: u64,
    /// Maximum host tool calls per program.
    pub max_tool_calls: u32,
    /// Maximum bytes in one binding request or response control message.
    pub max_control_message_bytes: u64,
}

impl ValidatedLimits {
    /// Validates a timeout and a core [`RunLimits`] value against the ceilings.
    ///
    /// # Errors
    ///
    /// Returns [`LimitsError`] when the timeout is zero or above the maximum,
    /// or when a limit is zero or above its ceiling.
    pub fn new(timeout: Duration, limits: RunLimits) -> Result<Self, LimitsError> {
        let timeout = validate_timeout(timeout)?;
        let limits = validate_run_limits(limits)?;
        Ok(Self {
            timeout,
            max_output_bytes: limits.max_output_bytes,
            max_memory_mb: limits.max_memory_mb,
            max_tool_calls: limits.max_tool_calls,
            max_control_message_bytes: MAX_CONTROL_MESSAGE_BYTES,
        })
    }

    /// Validates the timeout and limits carried by a core [`RunSpec`].
    ///
    /// # Errors
    ///
    /// Returns [`LimitsError`] when any value is outside its allowed range.
    pub fn from_run_spec(spec: &RunSpec) -> Result<Self, LimitsError> {
        Self::new(spec.timeout, spec.limits)
    }

    /// Returns the worker memory cap in bytes.
    #[must_use]
    pub fn max_memory_bytes(&self) -> u64 {
        self.max_memory_mb.saturating_mul(1024 * 1024)
    }

    /// Returns the worker memory cap as a [`usize`], saturating on narrow hosts.
    #[must_use]
    pub fn max_memory_bytes_usize(&self) -> usize {
        usize::try_from(self.max_memory_bytes()).unwrap_or(usize::MAX)
    }

    /// Validates the encoded size of one binding control message.
    ///
    /// # Errors
    ///
    /// Returns [`LimitsError::ControlMessageTooLarge`] when `bytes` exceeds the
    /// configured control-message cap.
    pub fn validate_control_message_len(&self, bytes: usize) -> Result<(), LimitsError> {
        validate_control_message_len(bytes, self.max_control_message_bytes)
    }
}

/// Validates a requested program timeout against the default and hard maximum.
///
/// `None` selects the default timeout; an explicit duration must be in
/// `1..=max`.
///
/// # Errors
///
/// Returns [`LimitsError`] when the timeout is zero or above `max`.
pub fn validate_requested_timeout(
    requested: Option<Duration>,
    default: Duration,
    max: Duration,
) -> Result<Duration, LimitsError> {
    let timeout = requested.unwrap_or(default);
    if timeout.is_zero() {
        return Err(LimitsError::ZeroTimeout);
    }
    if timeout > max {
        return Err(LimitsError::TimeoutTooLarge(timeout.as_millis() as u64));
    }
    Ok(timeout)
}

/// Validates one program timeout against the hard 600-second ceiling.
///
/// # Errors
///
/// Returns [`LimitsError`] when the timeout is zero or above the maximum.
pub fn validate_timeout(timeout: Duration) -> Result<Duration, LimitsError> {
    if timeout.is_zero() {
        return Err(LimitsError::ZeroTimeout);
    }
    if timeout > max_program_timeout() {
        return Err(LimitsError::TimeoutTooLarge(timeout.as_millis() as u64));
    }
    Ok(timeout)
}

/// Validates output, memory, and tool-call limits against their ceilings.
///
/// # Errors
///
/// Returns [`LimitsError`] when a limit is zero or above its ceiling.
pub fn validate_run_limits(limits: RunLimits) -> Result<RunLimits, LimitsError> {
    if limits.max_output_bytes == 0 || limits.max_output_bytes > MAX_OUTPUT_BYTES_CEILING {
        return Err(LimitsError::OutputBytesOutOfRange(limits.max_output_bytes));
    }
    if limits.max_memory_mb == 0 || limits.max_memory_mb > MAX_MEMORY_MB_CEILING {
        return Err(LimitsError::MemoryOutOfRange(limits.max_memory_mb));
    }
    if limits.max_tool_calls == 0 || limits.max_tool_calls > MAX_TOOL_CALLS_CEILING {
        return Err(LimitsError::ToolCallsOutOfRange(limits.max_tool_calls));
    }
    Ok(limits)
}

/// Validates the encoded size of one binding control message.
///
/// # Errors
///
/// Returns [`LimitsError::ControlMessageTooLarge`] when `bytes` exceeds `limit`.
pub fn validate_control_message_len(bytes: usize, limit: u64) -> Result<(), LimitsError> {
    let actual = u64::try_from(bytes).unwrap_or(u64::MAX);
    if actual > limit {
        return Err(LimitsError::ControlMessageTooLarge { actual, limit });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_ceilings_match_the_v1_contract() {
        assert_eq!(default_program_timeout(), Duration::from_secs(300));
        assert_eq!(max_program_timeout(), Duration::from_secs(600));
        assert_eq!(DEFAULT_MAX_OUTPUT_BYTES, 67_108_864);
        assert_eq!(DEFAULT_MAX_MEMORY_MB, 512);
        assert_eq!(DEFAULT_MAX_TOOL_CALLS, 2_048);
        assert_eq!(MAX_CONTROL_MESSAGE_BYTES, 16 * 1024 * 1024);

        let defaults = RunLimits::default();
        assert_eq!(defaults.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
        assert_eq!(defaults.max_memory_mb, DEFAULT_MAX_MEMORY_MB);
        assert_eq!(defaults.max_tool_calls, DEFAULT_MAX_TOOL_CALLS);
    }

    #[test]
    fn validated_limits_accept_defaults_and_convert_memory() {
        let limits = ValidatedLimits::new(default_program_timeout(), RunLimits::default()).unwrap();
        assert_eq!(limits.timeout, Duration::from_secs(300));
        assert_eq!(limits.max_memory_bytes(), 512 * 1024 * 1024);
        assert_eq!(limits.max_memory_bytes_usize(), 512 * 1024 * 1024);
        assert_eq!(limits.max_control_message_bytes, 16 * 1024 * 1024);
    }

    #[test]
    fn timeout_validation_rejects_zero_and_over_ceiling_and_accepts_boundary() {
        assert_eq!(
            validate_timeout(Duration::ZERO),
            Err(LimitsError::ZeroTimeout)
        );
        assert_eq!(
            validate_timeout(Duration::from_millis(1)),
            Ok(Duration::from_millis(1))
        );
        assert_eq!(
            validate_timeout(Duration::from_secs(600)),
            Ok(Duration::from_secs(600))
        );
        assert_eq!(
            validate_timeout(Duration::from_millis(600_001)),
            Err(LimitsError::TimeoutTooLarge(600_001))
        );
        assert_eq!(
            validate_requested_timeout(None, default_program_timeout(), max_program_timeout()),
            Ok(Duration::from_secs(300))
        );
        assert_eq!(
            validate_requested_timeout(
                Some(Duration::from_millis(1)),
                default_program_timeout(),
                max_program_timeout()
            ),
            Ok(Duration::from_millis(1))
        );
        assert_eq!(
            validate_requested_timeout(
                Some(Duration::from_secs(601)),
                default_program_timeout(),
                max_program_timeout()
            ),
            Err(LimitsError::TimeoutTooLarge(601_000))
        );
    }

    #[test]
    fn run_limit_validation_rejects_zero_and_over_ceiling() {
        let base = RunLimits::default();
        assert!(validate_run_limits(base).is_ok());

        let mut zero_output = base;
        zero_output.max_output_bytes = 0;
        assert_eq!(
            validate_run_limits(zero_output),
            Err(LimitsError::OutputBytesOutOfRange(0))
        );
        let mut huge_output = base;
        huge_output.max_output_bytes = MAX_OUTPUT_BYTES_CEILING + 1;
        assert_eq!(
            validate_run_limits(huge_output),
            Err(LimitsError::OutputBytesOutOfRange(
                MAX_OUTPUT_BYTES_CEILING + 1
            ))
        );
        let mut zero_memory = base;
        zero_memory.max_memory_mb = 0;
        assert_eq!(
            validate_run_limits(zero_memory),
            Err(LimitsError::MemoryOutOfRange(0))
        );
        let mut huge_memory = base;
        huge_memory.max_memory_mb = MAX_MEMORY_MB_CEILING + 1;
        assert_eq!(
            validate_run_limits(huge_memory),
            Err(LimitsError::MemoryOutOfRange(MAX_MEMORY_MB_CEILING + 1))
        );
        let mut zero_calls = base;
        zero_calls.max_tool_calls = 0;
        assert_eq!(
            validate_run_limits(zero_calls),
            Err(LimitsError::ToolCallsOutOfRange(0))
        );
        let mut huge_calls = base;
        huge_calls.max_tool_calls = MAX_TOOL_CALLS_CEILING + 1;
        assert_eq!(
            validate_run_limits(huge_calls),
            Err(LimitsError::ToolCallsOutOfRange(MAX_TOOL_CALLS_CEILING + 1))
        );
    }

    #[test]
    fn control_message_validation_enforces_exact_16_mib_cap() {
        let limits = ValidatedLimits::new(default_program_timeout(), RunLimits::default()).unwrap();
        assert!(limits.validate_control_message_len(0).is_ok());
        assert!(
            limits
                .validate_control_message_len(16 * 1024 * 1024)
                .is_ok()
        );
        assert_eq!(
            limits.validate_control_message_len(16 * 1024 * 1024 + 1),
            Err(LimitsError::ControlMessageTooLarge {
                actual: 16 * 1024 * 1024 + 1,
                limit: 16 * 1024 * 1024,
            })
        );
        assert_eq!(
            validate_control_message_len(1, 0),
            Err(LimitsError::ControlMessageTooLarge {
                actual: 1,
                limit: 0
            })
        );
    }
}
