use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt,
};

use serde_json::Value;
use strata_core::resource::{
    ResourceAttributes, ResourceDefinition, ResourceId, ResourceState, ResourceType,
};
use strum::{Display, EnumString};

/// Action planned for a single managed resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display, EnumString)]
pub enum PlannerOperations {
    #[strum(serialize = "+")]
    Create,
    #[strum(serialize = "~")]
    Update,
    #[strum(serialize = "-/+")]
    Replace,
    #[strum(serialize = "-")]
    Delete,
    #[strum(serialize = "")]
    NoOp,
}

/// Ordered list of resource-level changes computed between desired config and current state.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub changes: Vec<PlannedResourceChange>,
}

/// Planned operation and per-attribute diffs for one resource.
#[derive(Debug, PartialEq)]
pub struct PlannedResourceChange {
    pub resource_id: ResourceId,
    pub resource_type: ResourceType,
    pub operation: PlannerOperations,
    pub attribute_changes: Vec<AttributeChange>,
}

/// Diff for a single resource attribute, redacting values in `Debug` when `sensitive` is true.
#[derive(PartialEq)]
pub struct AttributeChange {
    pub name: String,
    pub current: Option<Value>,
    pub desired: Option<Value>,
    pub sensitive: bool,
}

impl fmt::Debug for AttributeChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = serde_json::Value::String("(sensitive value)".to_owned());
        formatter
            .debug_struct("AttributeChange")
            .field("name", &self.name)
            .field(
                "current",
                &if self.sensitive {
                    self.current.as_ref().map(|_| &redacted)
                } else {
                    self.current.as_ref()
                },
            )
            .field(
                "desired",
                &if self.sensitive {
                    self.desired.as_ref().map(|_| &redacted)
                } else {
                    self.desired.as_ref()
                },
            )
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

/// Stateless diff engine comparing desired [`ResourceDefinition`]s against current [`ResourceState`]s.
#[derive(Debug, Default)]
pub struct Planner;

impl Planner {
    /// Computes create, update, no-op, and delete changes matched by resource address.
    ///
    /// Detecting whether an update requires replacement is left to the engine/provider layer.
    #[tracing::instrument(
        level = "debug",
        skip(self, desired, current),
        fields(desired_resources = desired.len(), current_resources = current.len())
    )]
    pub fn plan(&self, desired: &[ResourceDefinition], current: &[ResourceState]) -> Plan {
        let current_by_id: HashMap<&str, &ResourceState> = current
            .iter()
            .map(|state| (state.address.0.as_str(), state))
            .collect();
        let desired_ids: HashSet<&str> = desired
            .iter()
            .map(|definition| definition.address.0.as_str())
            .collect();
        let mut changes = Vec::with_capacity(desired.len() + current.len());
        let mut creates = 0;
        let mut updates = 0;
        let mut deletes = 0;
        let mut no_ops = 0;

        for definition in desired {
            if let Some(state) = current_by_id.get(definition.address.0.as_str()) {
                let attribute_changes = attribute_changes(
                    &state.attributes,
                    &definition.attributes,
                    &state.sensitive_attributes,
                    &definition.sensitive_attributes,
                );
                let operation = if attribute_changes.is_empty() {
                    no_ops += 1;
                    PlannerOperations::NoOp
                } else {
                    updates += 1;
                    PlannerOperations::Update
                };

                changes.push(PlannedResourceChange {
                    resource_id: definition.address.clone(),
                    resource_type: definition.resource_type.clone(),
                    operation,
                    attribute_changes,
                });
            } else {
                creates += 1;
                changes.push(PlannedResourceChange {
                    resource_id: definition.address.clone(),
                    resource_type: definition.resource_type.clone(),
                    operation: PlannerOperations::Create,
                    attribute_changes: attribute_changes(
                        &ResourceAttributes::new(),
                        &definition.attributes,
                        &BTreeSet::new(),
                        &definition.sensitive_attributes,
                    ),
                });
            }
        }

        for state in current {
            if !desired_ids.contains(state.address.0.as_str()) {
                deletes += 1;
                changes.push(PlannedResourceChange {
                    resource_id: state.address.clone(),
                    resource_type: state.resource_type.clone(),
                    operation: PlannerOperations::Delete,
                    attribute_changes: attribute_changes(
                        &state.attributes,
                        &ResourceAttributes::new(),
                        &state.sensitive_attributes,
                        &BTreeSet::new(),
                    ),
                });
            }
        }

        let plan = Plan { changes };
        tracing::info!(
            planned_resources = plan.changes.len(),
            creates,
            updates,
            deletes,
            no_ops,
            "Resource planning completed"
        );

        plan
    }
}

fn attribute_changes(
    current: &ResourceAttributes,
    desired: &ResourceAttributes,
    current_sensitive: &BTreeSet<String>,
    desired_sensitive: &BTreeSet<String>,
) -> Vec<AttributeChange> {
    let mut changes = Vec::new();

    for (name, current_value) in current {
        let desired_value = desired.get(name);
        if desired_value != Some(current_value) {
            changes.push(AttributeChange {
                name: name.clone(),
                current: Some(current_value.clone()),
                desired: desired_value.cloned(),
                sensitive: current_sensitive.contains(name) || desired_sensitive.contains(name),
            });
        }
    }

    for (name, desired_value) in desired {
        if !current.contains_key(name) {
            changes.push(AttributeChange {
                name: name.clone(),
                current: None,
                desired: Some(desired_value.clone()),
                sensitive: desired_sensitive.contains(name),
            });
        }
    }

    changes.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition(address: &str, attributes: Value) -> ResourceDefinition {
        ResourceDefinition {
            address: ResourceId(address.to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(attributes).unwrap(),
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        }
    }

    fn state(address: &str, attributes: Value) -> ResourceState {
        ResourceState {
            address: ResourceId(address.to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(attributes).unwrap(),
            sensitive_attributes: BTreeSet::new(),
            provider_metadata: Default::default(),
            depends_on: Vec::new(),
        }
    }

    #[test]
    fn empty_inputs_produce_an_empty_plan() {
        let plan = Planner.plan(&[], &[]);

        assert!(plan.changes.is_empty());
    }

    #[test]
    fn empty_current_state_plans_creates() {
        let desired = [definition("file.new", json!({"content": "hello"}))];

        let plan = Planner.plan(&desired, &[]);

        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].operation, PlannerOperations::Create);
        assert_eq!(
            plan.changes[0].resource_id,
            ResourceId("file.new".to_owned())
        );
        assert_eq!(
            plan.changes[0].resource_type,
            ResourceType("local_file".to_owned())
        );
        assert_eq!(
            plan.changes[0].attribute_changes,
            vec![AttributeChange {
                name: "content".to_owned(),
                current: None,
                desired: Some(json!("hello")),
                sensitive: false,
            }]
        );
    }

    #[test]
    fn plan_marks_sensitive_changes_and_debug_redacts_values() {
        let secret = "planner-test-secret";
        let mut desired = definition("file.secret", json!({"password": secret}));
        desired.sensitive_attributes.insert("password".to_owned());

        let plan = Planner.plan(&[desired], &[]);
        let change = &plan.changes[0].attribute_changes[0];

        assert!(change.sensitive);
        assert!(!format!("{plan:?}").contains(secret));
        assert!(format!("{plan:?}").contains("(sensitive value)"));
    }

    #[test]
    fn empty_desired_state_plans_deletes() {
        let current = [state("file.old", json!({"content": "hello"}))];

        let plan = Planner.plan(&[], &current);

        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].operation, PlannerOperations::Delete);
        assert_eq!(
            plan.changes[0].attribute_changes,
            vec![AttributeChange {
                name: "content".to_owned(),
                current: Some(json!("hello")),
                desired: None,
                sensitive: false,
            }]
        );
    }

    #[test]
    fn plans_update_noop_create_and_delete_by_resource_id() {
        let desired = [
            definition("file.new", json!({"content": "new"})),
            definition("file.update", json!({"added": 2, "content": "new"})),
            definition("file.same", json!({"content": "same"})),
        ];
        let current = [
            state(
                "file.update",
                json!({"content": "old", "kept": true, "removed": true}),
            ),
            state("file.same", json!({"content": "same"})),
            state("file.delete", json!({"content": "old"})),
        ];

        let plan = Planner.plan(&desired, &current);

        assert_eq!(
            plan.changes
                .iter()
                .map(|change| (&*change.resource_id.0, change.operation))
                .collect::<Vec<_>>(),
            vec![
                ("file.new", PlannerOperations::Create),
                ("file.update", PlannerOperations::Update),
                ("file.same", PlannerOperations::NoOp),
                ("file.delete", PlannerOperations::Delete),
            ]
        );
        assert_eq!(
            plan.changes[1].attribute_changes,
            vec![
                AttributeChange {
                    name: "added".to_owned(),
                    current: None,
                    desired: Some(json!(2)),
                    sensitive: false,
                },
                AttributeChange {
                    name: "content".to_owned(),
                    current: Some(json!("old")),
                    desired: Some(json!("new")),
                    sensitive: false,
                },
                AttributeChange {
                    name: "kept".to_owned(),
                    current: Some(json!(true)),
                    desired: None,
                    sensitive: false,
                },
                AttributeChange {
                    name: "removed".to_owned(),
                    current: Some(json!(true)),
                    desired: None,
                    sensitive: false,
                },
            ]
        );
        assert!(plan.changes[2].attribute_changes.is_empty());
    }
}
