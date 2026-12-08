use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    OrgOwner,
    OrgAdmin,
    GroupAdmin,
    Member,
    ExternalGuest,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::OrgOwner => "org_owner",
            Role::OrgAdmin => "org_admin",
            Role::GroupAdmin => "group_admin",
            Role::Member => "member",
            Role::ExternalGuest => "external_guest",
        }
    }

    pub fn from_str_role(s: &str) -> Option<Self> {
        match s {
            "org_owner" => Some(Role::OrgOwner),
            "org_admin" => Some(Role::OrgAdmin),
            "group_admin" => Some(Role::GroupAdmin),
            "member" => Some(Role::Member),
            "external_guest" => Some(Role::ExternalGuest),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: String,
    pub email: String,
    pub display_name: String,
    pub role: Role,
    pub active: bool,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub admin_groups: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: String,
    pub text: String,
    pub enforcement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupPolicyRule {
    pub group_slug: String,
    pub id: String,
    pub text: String,
    pub enforcement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrgPolicy {
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
    #[serde(default)]
    pub denied_tools: Vec<String>,
    #[serde(default)]
    pub denied_domains: Vec<String>,
    #[serde(default = "default_classification")]
    pub data_classification: String,
    #[serde(default)]
    pub require_local_stt: bool,
}

impl Default for OrgPolicy {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            denied_tools: Vec::new(),
            denied_domains: Vec::new(),
            data_classification: default_classification(),
            require_local_stt: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupPolicy {
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub denied_tools: Vec<String>,
    #[serde(default)]
    pub denied_domains: Vec<String>,
    pub data_classification: Option<String>,
    pub require_local_stt: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub version: String,
    pub scope: String,
    pub content: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerPublic {
    pub id: String,
    pub name: String,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub scope: String,
    pub policy: String,
    #[serde(default)]
    pub requires_approval_tools: Vec<String>,
}

fn default_classification() -> String {
    "internal".to_string()
}

pub fn classification_rank(c: &str) -> Option<u8> {
    match c {
        "public" => Some(0),
        "internal" => Some(1),
        "confidential_local" => Some(2),
        _ => None,
    }
}

pub fn max_classification(a: &str, b: &str) -> String {
    let ra = classification_rank(a).unwrap_or(1);
    let rb = classification_rank(b).unwrap_or(1);
    if ra >= rb {
        a.to_string()
    } else {
        b.to_string()
    }
}
