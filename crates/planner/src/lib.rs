mod diff;
mod ordering;

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use strata_core::resource::{ResourceDefinition, ResourceId, ResourceState, ResourceType};
use strum::{Display, EnumString};

pub use diff::AttributeChange;

/// Represents the action Strata intends to perform on a resource.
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

/// The complete plan produced by the planner.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub changes: Vec<PlannedResourceChange>,
}

/// Describes what will happen to one resource.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedResourceChange {
    pub resource_id: ResourceId,
    pub resource_type: ResourceType,
    pub operation: PlannerOperations,
    pub create_before_destroy: bool,
    pub replacement_attributes: Vec<String>,
    pub attribute_changes: Vec<AttributeChange>,
}

/// Compares desired resource definitions against existing state.
#[derive(Debug, Default)]
pub struct Planner;

impl Planner {
    /// Computes the changes required to match the desired configuration.
    ///
    /// First, resource changes are calculated. Then they are ordered
    /// according to their dependencies.
    #[tracing::instrument(
        level = "debug",
        skip(self, desired, current),
        fields(
            desired_resources = desired.len(),
            current_resources = current.len()
        )
    )]
    pub fn plan(&self, desired: &[ResourceDefinition], current: &[ResourceState]) -> Result<Plan> {
        let current_by_id: HashMap<&ResourceId, &ResourceState> = current
            .iter()
            .map(|state| (&state.address, state))
            .collect();

        let desired_ids: HashSet<&ResourceId> = desired
            .iter()
            .map(|resource| &resource.definition.address)
            .collect();

        let mut changes = Vec::with_capacity(desired.len() + current.len());

        // Every desired resource either exists already or needs creating.
        for resource in desired {
            let definition = &resource.definition;

            let change = match current_by_id.get(&definition.address) {
                Some(state) => Self::plan_existing(resource, state),
                None => Self::plan_new(resource),
            };

            changes.push(change);
        }

        // Existing resources absent from configuration need deleting.
        for state in current {
            if !desired_ids.contains(&state.address) {
                changes.push(Self::plan_deleted(state));
            }
        }

        let mut plan = Plan { changes };

        self.order(&mut plan, desired, current)?;

        tracing::info!(
            planned_resources = plan.changes.len(),
            creates = Self::count(&plan, PlannerOperations::Create),
            updates = Self::count(&plan, PlannerOperations::Update),
            replacements = Self::count(&plan, PlannerOperations::Replace),
            deletes = Self::count(&plan, PlannerOperations::Delete),
            no_ops = Self::count(&plan, PlannerOperations::NoOp),
            "Resource planning completed"
        );

        Ok(plan)
    }

    /// Plans changes for a resource that already exists.
    fn plan_existing(
        resource: &ResourceDefinition,
        state: &ResourceState,
    ) -> PlannedResourceChange {
        let definition = &resource.definition;

        let attribute_changes = diff::attribute_changes(
            &state.attributes,
            &definition.attributes,
            &state.sensitive_attributes,
            &definition.sensitive_attributes,
        );

        let operation = if resource.recreate {
            PlannerOperations::Replace
        } else if attribute_changes.is_empty() {
            PlannerOperations::NoOp
        } else {
            PlannerOperations::Update
        };

        PlannedResourceChange {
            resource_id: definition.address.clone(),
            resource_type: definition.resource_type.clone(),
            operation,
            create_before_destroy: resource.create_before_destroy,
            replacement_attributes: Vec::new(),
            attribute_changes,
        }
    }

    /// Plans creation for a resource that does not exist yet.
    fn plan_new(resource: &ResourceDefinition) -> PlannedResourceChange {
        let definition = &resource.definition;

        PlannedResourceChange {
            resource_id: definition.address.clone(),
            resource_type: definition.resource_type.clone(),
            operation: PlannerOperations::Create,
            create_before_destroy: resource.create_before_destroy,
            replacement_attributes: Vec::new(),
            attribute_changes: diff::attribute_changes(
                &Default::default(),
                &definition.attributes,
                &Default::default(),
                &definition.sensitive_attributes,
            ),
        }
    }

    /// Plans deletion for a resource no longer declared in configuration.
    fn plan_deleted(state: &ResourceState) -> PlannedResourceChange {
        PlannedResourceChange {
            resource_id: state.address.clone(),
            resource_type: state.resource_type.clone(),
            operation: PlannerOperations::Delete,
            create_before_destroy: state.create_before_destroy,
            replacement_attributes: Vec::new(),
            attribute_changes: diff::attribute_changes(
                &state.attributes,
                &Default::default(),
                &state.sensitive_attributes,
                &Default::default(),
            ),
        }
    }

    fn count(plan: &Plan, operation: PlannerOperations) -> usize {
        plan.changes
            .iter()
            .filter(|change| change.operation == operation)
            .count()
    }

    /// Orders planned changes according to resource dependencies.
    pub fn order(
        &self,
        plan: &mut Plan,
        desired: &[ResourceDefinition],
        current: &[ResourceState],
    ) -> Result<()> {
        ordering::order(plan, desired, current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    use strata_core::resource::Definition;

    fn definition(address: &str, attributes: Value) -> ResourceDefinition {
        ResourceDefinition {
            definition: Definition {
                address: ResourceId(address.to_owned()),
                resource_type: ResourceType("local_file".to_owned()),
                attributes: serde_json::from_value(attributes).unwrap(),
                attribute_references: Vec::new(),
                depends_on: Vec::new(),
                sensitive_attributes: BTreeSet::new(),
            },
            create_before_destroy: false,
            recreate: false,
        }
    }

    fn state(address: &str, attributes: Value) -> ResourceState {
        ResourceState {
            address: ResourceId(address.to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(attributes).unwrap(),
            create_before_destroy: false,
            provider: None,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
            provider_metadata: Default::default(),
        }
    }

    #[test]
    fn empty_inputs_produce_an_empty_plan() {
        let plan = Planner.plan(&[], &[]).unwrap();
        assert!(plan.changes.is_empty());
    }

    #[test]
    fn empty_current_state_plans_creates() {
        let desired = [definition("file.new", json!({"content": "hello"}))];

        let plan = Planner.plan(&desired, &[]).unwrap();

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
    fn sensitive_values_are_redacted_in_debug_output() {
        let secret = "planner-test-secret";
        let mut desired = definition("file.secret", json!({"password": secret}));
        desired
            .definition
            .sensitive_attributes
            .insert("password".to_owned());

        let plan = Planner.plan(&[desired], &[]).unwrap();
        let change = &plan.changes[0].attribute_changes[0];

        assert!(change.sensitive);
        assert!(!format!("{plan:?}").contains(secret));
        assert!(format!("{plan:?}").contains("(sensitive value)"));
    }

    #[test]
    fn empty_desired_state_plans_deletes() {
        let current = [state("file.old", json!({"content": "hello"}))];

        let plan = Planner.plan(&[], &current).unwrap();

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
    fn recreate_forces_replacement() {
        let mut desired = definition("file.existing", json!({"content": "same"}));
        desired.recreate = true;

        let current = [state("file.existing", json!({"content": "same"}))];

        let plan = Planner.plan(&[desired], &current).unwrap();

        assert_eq!(plan.changes[0].operation, PlannerOperations::Replace);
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

        let plan = Planner.plan(&desired, &current).unwrap();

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
