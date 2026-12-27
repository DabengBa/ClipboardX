//! WebDAV synchronization run reports and the persisted status shown in the UI.
use serde::{Deserialize, Serialize};

/// Structured terminal status of a single E2EE WebDAV synchronization cycle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncCompletionStatus {
    /// All discoverable incremental batches and pending group-clock replays committed cleanly.
    #[default]
    Complete,
    /// At least one batch or push committed cleanly, but remaining batches or group-clock replay
    /// segments were deferred by the stage byte budget and must continue on a later cycle.
    PartialProgress,
    /// No batch was committed in this pass because remaining work was deferred by budget.
    DeferredByBudget,
    /// Network, cryptographic verification, or local persistence failed before completion.
    Failed,
    /// Repository epoch mismatch or structural divergence requires a full reconciliation pass.
    ReconciliationRequired,
    /// Another synchronization run owns the lease.
    Busy,
}

impl SyncCompletionStatus {
    /// Stable snake_case label suitable for CLI output and structured diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::PartialProgress => "partial_progress",
            Self::DeferredByBudget => "deferred_by_budget",
            Self::Failed => "failed",
            Self::ReconciliationRequired => "reconciliation_required",
            Self::Busy => "busy",
        }
    }
}

/// Summary metrics emitted by a single synchronization cycle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRunReport {
    pub pushed_events: usize,
    pub pulled_events: usize,
    pub pushed_blobs: usize,
    pub pulled_blobs: usize,
    #[serde(default)]
    pub status: SyncCompletionStatus,
    #[serde(default)]
    pub has_more_pending: bool,
    #[serde(default)]
    pub replay_remaining: bool,
}

impl SyncRunReport {
    /// Returns `true` only when the cycle finished all pending batches and group-clock replays.
    pub const fn is_complete(self) -> bool {
        matches!(self.status, SyncCompletionStatus::Complete)
            && !self.has_more_pending
            && !self.replay_remaining
    }
}
/// Direction of a single synchronization run so write-debounced uploads can execute lightweight
/// `PushOnly` transfers without issuing `PROPFIND`/peer pulls, while summon/periodic checks run
/// 1-RTT `PullOnly` probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncDirection {
    /// Push local changes (if any) and pull remote peer updates.
    #[default]
    Bidirectional,
    /// Push local incremental batches only; skip `PROPFIND` and all peer downloads.
    PushOnly,
    /// Pull remote peer updates only via 1-RTT `PROPFIND` fingerprint diffing.
    PullOnly,
}
/// Sanitized snapshot of the most recent E2EE WebDAV synchronization run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebDavSyncStatusRecord {
    pub last_attempt_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at_ms: Option<i64>,
    pub pushed_events: usize,
    pub pulled_events: usize,
    pub pushed_blobs: usize,
    pub pulled_blobs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limited_until_ms: Option<i64>,
    #[serde(default)]
    pub trigger: WebDavSyncTrigger,
    #[serde(default)]
    pub completion_status: SyncCompletionStatus,
    #[serde(default)]
    pub has_more_pending: bool,
}
/// Origin that initiated a recorded E2EE WebDAV synchronization attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebDavSyncTrigger {
    #[default]
    Manual,
    AutoPeriodic,
    AutoMutation,
    PanelSummon,
}
