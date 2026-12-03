//! Error types shared by every KeyAI module.

use thiserror::Error;

/// The single error type used across the crate.
///
/// Variants are grouped by subsystem so callers (and the CLI) can tell at a
/// glance where a failure originated. Secret values must never be embedded in
/// error strings.
#[derive(Debug, Error)]
pub enum KeyAiError {
    /// Configuration loading, parsing, or validation failed.
    #[error("config error: {0}")]
    Config(String),

    /// A secret could not be resolved, stored, or deleted.
    #[error("secret error: {0}")]
    Secret(String),

    /// Session/message persistence failed.
    #[error("storage error: {0}")]
    Storage(String),

    /// Single-instance socket handling failed.
    #[error("instance error: {0}")]
    Instance(String),

    /// An AI provider request failed (used by later milestones).
    #[error("provider error: {0}")]
    Provider(String),

    /// A tool invocation failed (used by later milestones).
    #[error("tool error: {0}")]
    Tool(String),

    /// Underlying I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Anything that does not fit the categories above.
    #[error("{0}")]
    Other(String),
}

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, KeyAiError>;
