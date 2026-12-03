#[derive(
    Debug,
    Clone,
    Copy,
    Hash,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentControlKind {
    Model,
    Permission,
    Effort,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlTarget {
    pub target: String,
    #[serde(default)]
    pub binding: Option<String>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlOptionsParams {
    pub target: String,
    #[serde(default)]
    pub binding: Option<String>,
    pub kind: AgentControlKind,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlSetParams {
    pub target: String,
    #[serde(default)]
    pub binding: Option<String>,
    pub kind: AgentControlKind,
    pub value: String,
    pub token: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlApproveParams {
    pub target: String,
    #[serde(default)]
    pub binding: Option<String>,
    pub value: String,
    pub token: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlState {
    pub provider: String,
    pub model: Option<String>,
    pub permission: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub effort_supported: bool,
    pub effort_read_only_reason: Option<String>,
    pub menu: Option<AgentControlMenu>,
    pub approval: Option<AgentControlMenu>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlMenu {
    pub token: String,
    pub title: String,
    pub description: Option<String>,
    pub scope: Option<String>,
    pub options: Vec<AgentControlOption>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct AgentControlOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
    pub description: Option<String>,
}
