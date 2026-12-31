//! Skill manifest types and TOML parsing.
//!
//! A skill manifest is a `skill.toml` file that declares:
//! - Package identity (name, version, api_version)
//! - Permissions (tools, knowledge_query, file_io)
//! - Skill definition (intent, scene, inputs, steps, on_failure)
//! - Validation cases (optional)

use serde::{Deserialize, Serialize};

use crate::error::SkillError;

/// The top-level skill manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillManifest {
    pub package: SkillPackage,
    #[serde(default)]
    pub permissions: SkillPermissions,
    pub skill: SkillDefinition,
    #[serde(default)]
    pub validation: Option<SkillValidation>,
}

/// Package identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPackage {
    pub name: String,
    pub version: String,
    pub api_version: u32,
}

/// Permission declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillPermissions {
    pub tools: Vec<String>,
    pub knowledge_query: bool,
    pub file_io: bool,
}

/// Skill definition: intent, scene, inputs, steps, the essential-ops
/// declaration, and failure strategy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub intent: String,
    pub scene: String,
    #[serde(default)]
    pub inputs: SkillInputs,
    #[serde(default)]
    pub steps: Vec<SkillStep>,
    /// The essential-operations declaration: one entry per route group a
    /// run must touch at least once (see [`EssentialOpsGroup`]).
    #[serde(default)]
    pub essential_ops: Vec<EssentialOpsGroup>,
    #[serde(default)]
    pub on_failure: FailureStrategy,
}

/// One essential-operations group: at least one of `any_of` must appear in
/// a run's recorded tool calls for the group to count as satisfied — the
/// route, not the result, is what the declaration pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EssentialOpsGroup {
    pub any_of: Vec<String>,
}

/// Input field declarations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillInputs {
    pub required: Vec<String>,
    pub optional: Vec<String>,
}

/// One step in the skill's execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SkillStep {
    /// Ask the user for information.
    Ask { ask: String },
    /// Invoke a tool.
    Tool {
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        type_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params_ref: Option<String>,
    },
    /// Run a check.
    Check {
        check: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<serde_json::Value>,
    },
}

/// Failure strategy for the skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStrategy {
    #[default]
    Ask,
    Abort,
    Rollback,
}

/// Validation case declarations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillValidation {
    pub cases: Vec<String>,
}

/// The verdict of [`SkillManifest::essential_ops_report`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EssentialOpsReport {
    /// Every declared group was satisfied by the recorded tool calls.
    pub satisfied: bool,
    /// The `any_of` lists of the groups no recorded call satisfied, in
    /// declaration order.
    pub unsatisfied_groups: Vec<Vec<String>>,
}

impl SkillManifest {
    /// Grade a run's recorded tool-call names against the skill's
    /// essential-ops declaration: each group is satisfied when at least one
    /// of its `any_of` names appears in `used`.
    pub fn essential_ops_report(&self, used: &[String]) -> EssentialOpsReport {
        let unsatisfied_groups: Vec<Vec<String>> = self
            .skill
            .essential_ops
            .iter()
            .filter(|group| !group.any_of.iter().any(|op| used.iter().any(|call| call == op)))
            .map(|group| group.any_of.clone())
            .collect();
        EssentialOpsReport {
            satisfied: unsatisfied_groups.is_empty(),
            unsatisfied_groups,
        }
    }

    /// Parse a skill manifest from TOML text.
    pub fn from_toml(text: &str) -> Result<Self, SkillError> {
        let manifest: SkillManifest =
            toml::from_str(text).map_err(|e| SkillError::ManifestParse(e.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate the manifest's invariants.
    pub fn validate(&self) -> Result<(), SkillError> {
        if self.package.name.trim().is_empty() {
            return Err(SkillError::Validation("package name is empty".into()));
        }
        if self.package.version.trim().is_empty() {
            return Err(SkillError::Validation("package version is empty".into()));
        }
        if self.package.api_version == 0 {
            return Err(SkillError::Validation("api_version must be > 0".into()));
        }
        if self.skill.intent.trim().is_empty() {
            return Err(SkillError::Validation("skill intent is empty".into()));
        }
        if self.skill.scene.trim().is_empty() {
            return Err(SkillError::Validation("skill scene is empty".into()));
        }
        Ok(())
    }

    /// Get the skill name (from the package).
    pub fn name(&self) -> &str {
        &self.package.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_MANIFEST: &str = r#"
[package]
name = "meeting-notes"
version = "0.2.1"
api_version = 1

[permissions]
tools = ["read_record", "update_record", "validate", "render"]
knowledge_query = true
file_io = false

[skill]
intent = "Draft a structured project note from source records"
scene = "notes, summaries, reports"

[skill.inputs]
required = ["topic", "audience", "sections", "tone"]
optional = ["length_limit"]

[[skill.steps]]
ask = "topic, audience"

[[skill.steps]]
tool = "update_record"
type_id = "summary"
params_ref = "derived"

[[skill.steps]]
check = "rule_set:format-rules"

[[skill.steps]]
check = "tool:validate"
expect = { complete = true }

on_failure = "ask"

[validation]
cases = ["cases/weekly-note.json", "cases/release-note.json"]
"#;

    #[test]
    fn parse_valid_manifest() {
        let manifest = SkillManifest::from_toml(VALID_MANIFEST).unwrap();
        assert_eq!(manifest.package.name, "meeting-notes");
        assert_eq!(manifest.package.version, "0.2.1");
        assert_eq!(manifest.package.api_version, 1);
        assert_eq!(manifest.permissions.tools.len(), 4);
        assert!(manifest.permissions.knowledge_query);
        assert!(!manifest.permissions.file_io);
        assert_eq!(manifest.skill.inputs.required.len(), 4);
        assert_eq!(manifest.skill.inputs.optional.len(), 1);
        assert_eq!(manifest.skill.steps.len(), 4);
        assert_eq!(manifest.skill.on_failure, FailureStrategy::Ask);
        assert!(manifest.validation.is_some());
    }

    #[test]
    fn parse_minimal_manifest() {
        let text = r#"
[package]
name = "test-skill"
version = "1.0.0"
api_version = 1

[skill]
intent = "Test intent"
scene = "test"
"#;
        let manifest = SkillManifest::from_toml(text).unwrap();
        assert_eq!(manifest.package.name, "test-skill");
        assert!(manifest.permissions.tools.is_empty());
        assert!(!manifest.permissions.knowledge_query);
        assert!(manifest.skill.inputs.required.is_empty());
        assert!(manifest.skill.steps.is_empty());
        assert_eq!(manifest.skill.on_failure, FailureStrategy::Ask);
        assert!(manifest.validation.is_none());
    }

    #[test]
    fn reject_empty_name() {
        let text = r#"
[package]
name = ""
version = "1.0.0"
api_version = 1

[skill]
intent = "Test"
scene = "test"
"#;
        assert!(SkillManifest::from_toml(text).is_err());
    }

    #[test]
    fn reject_zero_api_version() {
        let text = r#"
[package]
name = "test"
version = "1.0.0"
api_version = 0

[skill]
intent = "Test"
scene = "test"
"#;
        assert!(SkillManifest::from_toml(text).is_err());
    }

    #[test]
    fn step_ask_variant() {
        let step = SkillStep::Ask {
            ask: "topic".into(),
        };
        match step {
            SkillStep::Ask { ask } => assert_eq!(ask, "topic"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn step_tool_variant() {
        let step = SkillStep::Tool {
            tool: "update_record".into(),
            type_id: Some("summary".into()),
            params_ref: Some("derived".into()),
        };
        match step {
            SkillStep::Tool {
                tool,
                type_id,
                params_ref,
            } => {
                assert_eq!(tool, "update_record");
                assert_eq!(type_id.as_deref(), Some("summary"));
                assert_eq!(params_ref.as_deref(), Some("derived"));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn step_check_variant() {
        let step = SkillStep::Check {
            check: "rule_set:bend-rules".into(),
            expect: None,
        };
        match step {
            SkillStep::Check { check, expect } => {
                assert_eq!(check, "rule_set:bend-rules");
                assert!(expect.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn failure_strategy_abort() {
        let text = r#"
[package]
name = "test"
version = "1.0.0"
api_version = 1

[skill]
intent = "Test"
scene = "test"
on_failure = "abort"
"#;
        let manifest = SkillManifest::from_toml(text).unwrap();
        assert_eq!(manifest.skill.on_failure, FailureStrategy::Abort);
    }

    #[test]
    fn failure_strategy_rollback() {
        let text = r#"
[package]
name = "test"
version = "1.0.0"
api_version = 1

[skill]
intent = "Test"
scene = "test"
on_failure = "rollback"
"#;
        let manifest = SkillManifest::from_toml(text).unwrap();
        assert_eq!(manifest.skill.on_failure, FailureStrategy::Rollback);
    }
}
