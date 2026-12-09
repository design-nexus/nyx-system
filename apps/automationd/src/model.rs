use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    process::{Command, Stdio},
};
use zbus::zvariant::Type;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub id: String,
    #[serde(default = "active")]
    pub enabled: bool,
    pub trigger: Trigger,
    #[serde(default)]
    pub conditions: Vec<Condition>,
    pub steps: Vec<Step>,
}

fn active() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub kind: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub action: String,
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, Type)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub topic: String,
    pub field: String,
    pub operator: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Type)]
pub struct Record {
    pub id: String,
    pub trigger: String,
    pub timestamp: u64,
    pub status: String,
    pub completed_steps: u32,
    pub message: String,
}

pub const EVENT_TOPICS: &[&str] = &["battery", "network", "power"];
pub const WORKFLOW_LIMIT: usize = 64;
pub const HISTORY_LIMIT: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    Bool(bool),
    Number(f64),
    String(String),
}

pub type Snapshot = HashMap<String, HashMap<String, FieldValue>>;

pub fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub fn condition_kind(topic: &str, field: &str) -> Option<&'static str> {
    match (topic, field) {
        ("battery", "onBattery" | "present" | "lidClosed")
        | ("network", "enabled" | "wifiEnabled") => Some("boolean"),
        ("battery", "percent") | ("network", "connectivity") => Some("number"),
        ("power", "profile") | ("network", "primaryType") => Some("string"),
        _ => None,
    }
}

pub fn parameter_kind(action: &str, name: &str) -> Option<&'static str> {
    match (action, name) {
        ("app.launch", "desktop_id") => Some("string"),
        ("workspace.focus", "workspace") => Some("integer"),
        ("power.set-profile", "profile") => Some("string"),
        _ => None,
    }
}

pub fn validate_step(step: &Step) -> Result<()> {
    let required = match step.action.as_str() {
        "app.launch" => Some("desktop_id"),
        "workspace.focus" => Some("workspace"),
        "power.set-profile" => Some("profile"),
        "session.lock" | "notifications.toggle-dnd" => None,
        _ => bail!("Action {} is unavailable to workflows", step.action),
    };
    if let Some(required) = required {
        ensure!(
            step.parameters.contains_key(required),
            "Missing parameter {required}"
        );
    }
    ensure!(step.parameters.len() <= 4, "Too many step parameters");
    for (key, value) in &step.parameters {
        ensure!(value.len() <= 256, "Action parameter is too large");
        match parameter_kind(&step.action, key) {
            Some("integer") => {
                let n = value.parse::<i64>()?;
                ensure!((1..=100).contains(&n), "Workspace must be between 1 and 100");
            }
            Some("string") => {
                ensure!(!value.chars().any(char::is_control), "Invalid parameter characters");
                if step.action == "power.set-profile" {
                    ensure!(
                        matches!(value.as_str(), "power-saver" | "balanced" | "performance"),
                        "Unsupported power profile"
                    );
                } else if step.action == "app.launch" {
                    ensure!(
                        !value.is_empty()
                            && value.len() <= 128
                            && value.as_bytes()[0].is_ascii_alphanumeric()
                            && value
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                        "Invalid desktop_id"
                    );
                }
            }
            _ => bail!("Unknown parameter {key}"),
        }
    }
    Ok(())
}

pub fn validate_workflow_with(
    workflow: &Workflow,
    check_calendar: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    ensure!(
        valid_id(&workflow.id),
        "Use a 1-48 character workflow ID containing letters, digits or underscores"
    );
    let trigger = &workflow.trigger;
    match trigger.kind.as_str() {
        "manual" if trigger.value.is_empty() => {}
        "system" if EVENT_TOPICS.contains(&trigger.value.as_str()) => {
            ensure!(
                workflow
                    .conditions
                    .iter()
                    .any(|condition| condition.topic == trigger.value),
                "A system trigger needs a condition on its topic"
            );
        }
        "calendar"
            if !trigger.value.is_empty()
                && trigger.value.len() <= 128
                && !trigger.value.chars().any(char::is_control) =>
        {
            check_calendar(&trigger.value)?;
        }
        _ => bail!("Invalid workflow trigger"),
    }
    ensure!(
        workflow.conditions.len() <= 8 && (1..=12).contains(&workflow.steps.len()),
        "Supply one to 12 steps and up to eight conditions"
    );
    for condition in &workflow.conditions {
        let kind = condition_kind(&condition.topic, &condition.field)
            .context("Unknown condition field")?;
        ensure!(condition.value.len() <= 128, "Condition value is too large");
        match kind {
            "boolean" => {
                condition.value.parse::<bool>()?;
            }
            "number" => ensure!(
                condition.value.parse::<f64>()?.is_finite(),
                "Invalid number condition"
            ),
            _ => {}
        }
        ensure!(
            matches!(condition.operator.as_str(), "eq" | "ne")
                || (kind == "number" && matches!(condition.operator.as_str(), "lt" | "gt")),
            "Unsupported condition operator"
        );
    }
    for step in &workflow.steps {
        validate_step(step)?;
    }
    Ok(())
}

pub fn validate_workflow(workflow: &Workflow) -> Result<()> {
    validate_workflow_with(workflow, |expr| {
        let bin = std::env::var("NYX_SYSTEMD_ANALYZE_BIN").unwrap_or_else(|_| "systemd-analyze".into());
        let status = Command::new(bin)
            .args(["calendar", "--", expr])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("Could not run systemd-analyze")?;
        ensure!(status.success(), "Invalid systemd calendar expression");
        Ok(())
    })
}

pub fn evaluate_conditions(snapshot: &Snapshot, conditions: &[Condition]) -> Result<bool> {
    if conditions.is_empty() {
        return Ok(true);
    }
    for condition in conditions {
        let actual = snapshot
            .get(&condition.topic)
            .and_then(|fields| fields.get(&condition.field))
            .with_context(|| format!("{} {} unavailable", condition.topic, condition.field))?;
        let order = match (condition_kind(&condition.topic, &condition.field), actual) {
            (Some("boolean"), FieldValue::Bool(b)) => b.cmp(&condition.value.parse::<bool>()?),
            (Some("string"), FieldValue::String(s)) => s.as_str().cmp(condition.value.as_str()),
            (Some("number"), FieldValue::Number(n)) => n
                .partial_cmp(&condition.value.parse::<f64>()?)
                .context("Observed value is not finite")?,
            _ => bail!("Condition type mismatch for {}.{}", condition.topic, condition.field),
        };
        let passes = match condition.operator.as_str() {
            "eq" => order.is_eq(),
            "ne" => !order.is_eq(),
            "lt" => order.is_lt(),
            "gt" => order.is_gt(),
            _ => false,
        };
        if !passes {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Edge-trigger latch: returns true only on false->true transition, and rearms on true->false.
pub fn update_latch(latches: &mut HashSet<String>, id: &str, matched: bool) -> bool {
    if !matched {
        latches.remove(id);
        false
    } else {
        latches.insert(id.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_workflow() -> Workflow {
        Workflow {
            id: "quiet_on_battery".into(),
            enabled: true,
            trigger: Trigger {
                kind: "system".into(),
                value: "battery".into(),
            },
            conditions: vec![Condition {
                topic: "battery".into(),
                field: "onBattery".into(),
                operator: "eq".into(),
                value: "true".into(),
            }],
            steps: vec![Step {
                action: "notifications.toggle-dnd".into(),
                parameters: BTreeMap::new(),
            }],
        }
    }

    #[test]
    fn validates_and_rejects_bad_workflows() {
        assert!(validate_workflow_with(&sample_workflow(), |_| Ok(())).is_ok());

        let mut bad_id = sample_workflow();
        bad_id.id = "../bad".into();
        assert!(validate_workflow_with(&bad_id, |_| Ok(())).is_err());

        let mut bad_action = sample_workflow();
        bad_action.steps[0].action = "shell.exec".into();
        assert!(validate_workflow_with(&bad_action, |_| Ok(())).is_err());

        let mut missing_param = sample_workflow();
        missing_param.steps[0].action = "app.launch".into();
        assert!(validate_workflow_with(&missing_param, |_| Ok(())).is_err());

        let mut bad_op = sample_workflow();
        bad_op.conditions[0].operator = "lt".into(); // boolean only allows eq/ne
        assert!(validate_workflow_with(&bad_op, |_| Ok(())).is_err());
    }

    #[test]
    fn evaluates_conditions_and_edge_latches() {
        let mut snap = Snapshot::new();
        let mut bat = HashMap::new();
        bat.insert("onBattery".into(), FieldValue::Bool(true));
        bat.insert("percent".into(), FieldValue::Number(18.0));
        snap.insert("battery".into(), bat);

        let conds = vec![
            Condition {
                topic: "battery".into(),
                field: "onBattery".into(),
                operator: "eq".into(),
                value: "true".into(),
            },
            Condition {
                topic: "battery".into(),
                field: "percent".into(),
                operator: "lt".into(),
                value: "20".into(),
            },
        ];
        assert!(evaluate_conditions(&snap, &conds).unwrap());

        let mut latches = HashSet::new();
        assert!(update_latch(&mut latches, "w1", true));
        assert!(!update_latch(&mut latches, "w1", true));
        assert!(!update_latch(&mut latches, "w1", false));
        assert!(update_latch(&mut latches, "w1", true));
    }
}
