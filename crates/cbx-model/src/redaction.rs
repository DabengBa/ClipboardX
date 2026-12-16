//! Pluggable layered display-time redaction contracts shared across deterministic offline
//! detectors (Layer 1) and optional out-of-process semantic guard plugins (Layer 2).

use serde::{Deserialize, Serialize};

/// Category of sensitive fragment matched for display-time preview redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitiveKind {
    Secret,
    PrivateKey,
    BearerToken,
    SecretAssignment,
    Phone,
    Email,
    PaymentCard,
    NationalId,
}

impl SensitiveKind {
    /// Human-readable default badge label for this sensitive category.
    pub const fn default_label(self) -> &'static str {
        match self {
            Self::Secret => "Sensitive Secret",
            Self::PrivateKey => "Private Key",
            Self::BearerToken => "Bearer Token",
            Self::SecretAssignment => "Secret Assignment",
            Self::Phone => "Phone Number",
            Self::Email => "Email Address",
            Self::PaymentCard => "Payment Card",
            Self::NationalId => "National ID",
        }
    }

    /// Priority rank used when merging overlapping spans from multiple redaction layers.
    pub const fn merge_priority(self) -> u8 {
        match self {
            Self::PrivateKey => 8,
            Self::Secret => 7,
            Self::BearerToken => 6,
            Self::SecretAssignment => 5,
            Self::PaymentCard => 4,
            Self::NationalId => 3,
            Self::Phone => 2,
            Self::Email => 1,
        }
    }
}

/// Detection layer that produced a [`RedactionSpan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionLayer {
    /// Built-in zero-dependency, zero-latency deterministic and entropy rules.
    Deterministic,
    /// Optional out-of-process semantic guard plugin (e.g. local PII model cache).
    ExternalPlugin,
}

/// UTF-8 byte-bounded span describing a detected sensitive fragment within text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedactionSpan {
    pub start: usize,
    pub end: usize,
    pub kind: SensitiveKind,
    pub label: String,
    pub confidence: f32,
    pub layer: RedactionLayer,
}

/// Complete display-time redaction result retaining safe prefix/suffix cues alongside span metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewRedaction {
    pub primary_label: String,
    pub primary_kind: SensitiveKind,
    pub masked_text: String,
    pub spans: Vec<RedactionSpan>,
}
