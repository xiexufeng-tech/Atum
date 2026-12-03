//! Settings reported by the specific foreground Codex client and its bound rollout.
use serde_json::Value;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Settings {
    pub model: Option<String>,
    pub permission: Option<String>,
    pub effort: Option<String>,
}

fn label(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    (!text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn effort(payload: &Value) -> Option<String> {
    label(&payload["effort"]).or_else(|| label(&payload["reasoning_effort"]))
}

impl Settings {
    pub(super) fn startup(row: &Value) -> Self {
        Self {
            model: label(&row["model"]),
            permission: None,
            effort: effort(row),
        }
    }

    pub(super) fn turn(payload: &Value) -> Self {
        Self {
            model: label(&payload["model"]),
            permission: permission(payload),
            effort: effort(payload),
        }
    }

    pub(super) fn apply_override(&mut self, payload: &Value) {
        if !payload["model"].is_null() {
            self.model = label(&payload["model"]);
        }
        if let Some(value) = effort(payload) {
            self.effort = Some(value);
        } else if !payload["model"].is_null() {
            self.effort = None;
        }
        if has_permission_fields(payload) {
            self.permission = permission(payload);
        }
    }
}

pub(super) fn has_permission_fields(payload: &Value) -> bool {
    [
        "active_permission_profile",
        "approval_policy",
        "approvals_reviewer",
        "sandbox_policy",
    ]
    .iter()
    .any(|key| !payload[key].is_null())
}

fn permission(payload: &Value) -> Option<String> {
    let policy = label(&payload["approval_policy"])?;
    let profile = label(&payload["active_permission_profile"]["id"]);
    let reviewer = payload["approvals_reviewer"].as_str();
    // These are the selections in Codex's native permissions menu. Preserve
    // other policy/profile combinations verbatim instead of implying a preset.
    let value = match (profile.as_deref(), policy.as_str(), reviewer) {
        (Some(":workspace"), "on-request", Some("user")) => "Ask for approval".into(),
        (Some(":workspace"), "on-request", Some("auto_review" | "auto-review")) => {
            "Approve for me".into()
        }
        // UserTurn can omit reviewer and inherit it from the server. Only
        // the subsequent turn_context identifies which workspace mode ran.
        (Some(":workspace"), "on-request", None) => return None,
        (Some(":read-only"), "on-request", _) => "Read Only".into(),
        (Some(":danger-full-access"), "never", _) => "Full Access".into(),
        (other, _, _) => {
            let mode = other
                .map(str::to_owned)
                .or_else(|| label(&payload["sandbox_policy"]["type"]))?;
            format!("{mode} ({policy})")
        }
    };
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn workspace_turn_without_a_reviewer_waits_for_the_effective_context() {
        let mut turn = json!({"model":"local-model", "active_permission_profile":{"id":":workspace"}, "approval_policy":"on-request", "approvals_reviewer":null});
        assert!(Settings::turn(&turn).permission.is_none());
        turn["approvals_reviewer"] = json!("user");
        assert_eq!(
            Settings::turn(&turn).permission.as_deref(),
            Some("Ask for approval")
        );
    }
    #[test]
    fn current_policy_matches_only_the_native_combination() {
        let mut values = json!({"model":"fixture", "active_permission_profile":{"id":":workspace"}, "approval_policy":"on-request","approvals_reviewer":"auto_review"});
        assert_eq!(
            Settings::turn(&values).permission.as_deref(),
            Some("Approve for me")
        );
        values["approval_policy"] = json!("never");
        assert_eq!(
            Settings::turn(&values).permission.as_deref(),
            Some(":workspace (never)")
        );
        values["active_permission_profile"]["id"] = json!("project-strict");
        assert_eq!(
            Settings::turn(&values).permission.as_deref(),
            Some("project-strict (never)")
        );
        let mut settings = Settings::turn(&values);
        settings.apply_override(&json!({"model":"changed","active_permission_profile":null}));
        assert_eq!(settings.model.as_deref(), Some("changed"));
        assert_eq!(settings.permission, Settings::turn(&values).permission);
        settings.apply_override(&json!({"approval_policy":"unless-trusted"}));
        assert_eq!(settings.permission, None);
    }
}
