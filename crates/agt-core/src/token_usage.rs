//! Unified token accounting types shared by Native inference, Harness drivers,
//! runtime storage, CLI, and the Web console.
use serde::{Deserialize, Serialize};

/// Normalized token counts for one model request attempt or Harness turn.
///
/// Subset fields (`cached`, `cache_write`, `reasoning`) must never be added on
/// top of `input` / `output` when computing `total`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<UsageQuality>,
}

impl TokenUsage {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cached.is_none()
            && self.cache_write.is_none()
            && self.reasoning.is_none()
            && self.total.is_none()
    }

    pub fn has_total(&self) -> bool {
        self.total.is_some()
    }

    pub fn from_total(total: u64) -> Self {
        Self {
            total: (total > 0).then_some(total),
            quality: (total > 0).then_some(UsageQuality::Exact),
            ..Default::default()
        }
    }
}

/// Business purpose of the model call initiated by AGT.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsagePurpose {
    Execution,
    Participation,
    Triage,
    ModelReview,
    Compaction,
    Mixed,
}

impl UsagePurpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Execution => "execution",
            Self::Participation => "participation",
            Self::Triage => "triage",
            Self::ModelReview => "model_review",
            Self::Compaction => "compaction",
            Self::Mixed => "mixed",
        }
    }

    pub const fn is_judgment(self) -> bool {
        matches!(self, Self::Participation | Self::Triage | Self::ModelReview)
    }

    pub const fn is_auxiliary(self) -> bool {
        self.is_judgment() || matches!(self, Self::Compaction)
    }
}

/// Where the token numbers came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    Provider,
    Harness,
    Unavailable,
}

impl UsageSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Harness => "harness",
            Self::Unavailable => "unavailable",
        }
    }
}

/// How trustworthy the recorded total is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageQuality {
    Exact,
    Derived,
    Missing,
}

impl UsageQuality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Derived => "derived",
            Self::Missing => "missing",
        }
    }
}

/// Outcome of the underlying model request attempt or Harness turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOutcome {
    Succeeded,
    Failed,
    Canceled,
}

impl UsageOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}
