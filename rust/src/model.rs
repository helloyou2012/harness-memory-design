//! Core value types for the synchronous write path.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Preference,
    Fact,
    Decision,
    Domain,
    Experience,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Preference => "preference",
            Kind::Fact => "fact",
            Kind::Decision => "decision",
            Kind::Domain => "domain",
            Kind::Experience => "experience",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Preference => "P",
            Kind::Fact => "F",
            Kind::Decision => "D",
            Kind::Domain => "K",
            Kind::Experience => "X",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    UserStated,
    ExternalObserved,
    ModelInferred,
}

impl Provenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Provenance::UserStated => "user_stated",
            Provenance::ExternalObserved => "external_observed",
            Provenance::ModelInferred => "model_inferred",
        }
    }

    pub fn rank(self, trust: SourceTrust) -> i32 {
        match self {
            Provenance::UserStated => 3,
            Provenance::ExternalObserved => match trust {
                SourceTrust::ExternalHigh => 2,
                _ => 1,
            },
            Provenance::ModelInferred => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceTrust {
    User,
    Assistant,
    Tool,
    ExternalHigh,
    ExternalLow,
}

impl SourceTrust {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceTrust::User => "user",
            SourceTrust::Assistant => "assistant",
            SourceTrust::Tool => "tool",
            SourceTrust::ExternalHigh => "external-high",
            SourceTrust::ExternalLow => "external-low",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Layer {
    L0,
    L1,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Layer::L0 => "L0",
            Layer::L1 => "L1",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub scope_type: String,
    pub scope_id: String,
}

impl Scope {
    pub fn user(id: impl Into<String>) -> Self {
        Self {
            scope_type: "user".to_string(),
            scope_id: id.into(),
        }
    }

    pub fn project(id: impl Into<String>) -> Self {
        Self {
            scope_type: "project".to_string(),
            scope_id: id.into(),
        }
    }

    pub fn label(&self) -> String {
        format!("{}:{}", self.scope_type, self.scope_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub event_id: String,
    pub quote: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteOp {
    Create,
    Correct,
    Confirm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteIntent {
    pub op: WriteOp,
    pub kind: Kind,
    pub scope: Scope,
    pub subject: String,
    pub attribute: String,
    pub content: String,
    pub summary: Option<String>,
    pub provenance: Provenance,
    pub source_trust: SourceTrust,
    pub layer: Layer,
    pub pinned: bool,
    pub sensitivity: String,
    pub evidence: Vec<EvidenceRef>,
    pub condition_json: Option<String>,
    pub idem_key: Option<String>,
    pub expected_row_version: Option<i64>,
    pub actor: String,
    pub origin: String,
}

impl WriteIntent {
    pub fn summary_or_truncate(&self) -> String {
        match &self.summary {
            Some(summary) if !summary.trim().is_empty() => summary.clone(),
            _ => self.content.chars().take(40).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResult {
    pub record_id: String,
    pub version: i64,
    pub status: String,
    pub conflicts: Vec<String>,
}
