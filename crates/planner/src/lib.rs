use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt,
};

use anyhow::{Result, anyhow};
use petgraph::{algo::toposort, graph::DiGraph};
use serde_json::Value;
use strata_core::resource::{
    ResourceAttributes, ResourceDefinition, ResourceId, ResourceState, ResourceType,
};
use strum::{Display, EnumString};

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
/// Each entry describes one resource and its intended operation.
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

    /// Whether replacement should create the new resource before destroying the old one.
    pub create_before_destroy: bool,

    /// Attribute paths responsible for a replacement, if the provider supplies them.
    pub replacement_attributes: Vec<String>,

    /// Individual attribute differences between current and desired configuration.
    pub attribute_changes: Vec<AttributeChange>,
}

/// Describes the difference between one current and desired attribute value.
#[derive(Clone, PartialEq)]
pub struct AttributeChange {
    pub name: String,
    pub current: Option<Value>,
    pub desired: Option<Value>,
    pub sensitive: bool,
}

/// Custom Debug implementation to prevent sensitive values from appearing in logs.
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

/// Stateless planner that compares desired configuration against the existing state.
#[derive(Debug, Default)]
pub struct Planner;

impl Planner {
    /// Orders planned operations according to resource dependencies.
    #[tracing::instrument(
        level = "debug",
        skip(self, desired, plan),
        fields(changes = plan.changes.len(), desired = desired.len())
    )]
    pub fn order(&self, plan: &mut Plan, desired: &[ResourceDefinition]) -> Result<()> {
        tracing::debug!(
            changes = plan.changes.len(),
            "Ordering planned resource changes"
        );
        let mut graph: DiGraph<ResourceId, ()> = DiGraph::new();
        let mut nodes = HashMap::new();

        // Add all planned resources to the graph and map their IDs to node indices.
        for change in &plan.changes {
            let node = graph.add_node(change.resource_id.clone());
            nodes.insert(change.resource_id.clone(), node);
        }

        for definition in desired {
            let resource = nodes.get(&definition.address).ok_or_else(|| {
                anyhow!("Such node doesn't exist and yet it's being defined... how?")
            })?;
            for dependency in &definition.depends_on {
                let dependency_node = nodes
                    .get(dependency)
                    .ok_or_else(|| anyhow!("Dependency `{}` is not in the plan", dependency))?;

                graph.add_edge(*dependency_node, *resource, ());
            }
        }

        let order = toposort(&graph, None).map_err(|e| {
            let node = e.node_id();
            anyhow!(
                "Dependency cycle detected involving resource `{}`",
                graph[node]
            )
        })?;

        let mut ordered_changes: Vec<PlannedResourceChange> =
            Vec::with_capacity(plan.changes.len());

        for node in order {
            let resource_id = &graph[node];

            let change = plan
                .changes
                .iter()
                .find(|change| &change.resource_id == resource_id)
                .ok_or_else(|| anyhow!("Planned change for `{}` disappeared", resource_id))?;

            ordered_changes.push(change.clone());
        }

        plan.changes = ordered_changes;
        Ok(())
    }

    /// Computes the changes required to bring existing resources in line with configuration.
    #[tracing::instrument(
        level = "debug",
        skip(self, desired, current),
        fields(desired_resources = desired.len(), current_resources = current.len())
    )]
    pub fn plan(&self, desired: &[ResourceDefinition], current: &[ResourceState]) -> Result<Plan> {
        // Index existing resources by address for fast lookups.
        let current_by_id: HashMap<&str, &ResourceState> = current
            .iter()
            .map(|state| (state.address.0.as_str(), state))
            .collect();

        // Track all desired addresses so we can identify resources that should be deleted.
        let desired_ids: HashSet<&str> = desired
            .iter()
            .map(|definition| definition.address.0.as_str())
            .collect();

        let mut changes = Vec::with_capacity(desired.len() + current.len());

        // Counters used for the final planning summary.
        let mut creates = 0;
        let mut updates = 0;
        let mut deletes = 0;
        let mut no_ops = 0;

        // Compare every configured resource against its existing state.
        for definition in desired {
            if let Some(state) = current_by_id.get(definition.address.0.as_str()) {
                // Resource exists: calculate differences between its current and desired attributes.
                let attribute_changes = attribute_changes(
                    &state.attributes,
                    &definition.attributes,
                    &state.sensitive_attributes,
                    &definition.sensitive_attributes,
                );

                // No differences means no operation; otherwise, plan an update.
                let operation = if attribute_changes.is_empty() {
                    no_ops += 1;
                    PlannerOperations::NoOp
                } else {
                    updates += 1;
                    PlannerOperations::Update
                };

                // Record the planned operation and its attribute differences.
                changes.push(PlannedResourceChange {
                    resource_id: definition.address.clone(),
                    resource_type: definition.resource_type.clone(),
                    operation,
                    create_before_destroy: definition.create_before_destroy,
                    replacement_attributes: Vec::new(),
                    attribute_changes,
                });
            } else {
                // Resource does not exist yet: plan its creation.
                creates += 1;

                changes.push(PlannedResourceChange {
                    resource_id: definition.address.clone(),
                    resource_type: definition.resource_type.clone(),
                    operation: PlannerOperations::Create,
                    create_before_destroy: definition.create_before_destroy,
                    replacement_attributes: Vec::new(),

                    // Treat every desired attribute as a newly introduced value.
                    attribute_changes: attribute_changes(
                        &ResourceAttributes::new(),
                        &definition.attributes,
                        &BTreeSet::new(),
                        &definition.sensitive_attributes,
                    ),
                });
            }
        }

        // Find existing resources that are no longer present in the desired configuration.
        for state in current {
            if !desired_ids.contains(state.address.0.as_str()) {
                // Resource is no longer declared: plan its deletion.
                deletes += 1;

                changes.push(PlannedResourceChange {
                    resource_id: state.address.clone(),
                    resource_type: state.resource_type.clone(),
                    operation: PlannerOperations::Delete,
                    create_before_destroy: state.create_before_destroy,
                    replacement_attributes: Vec::new(),

                    // Treat every existing attribute as a removed value.
                    attribute_changes: attribute_changes(
                        &state.attributes,
                        &ResourceAttributes::new(),
                        &state.sensitive_attributes,
                        &BTreeSet::new(),
                    ),
                });
            }
        }

        // Assemble the final plan and emit a summary for diagnostics.
        let mut plan = Plan { changes };

        Self::order(&self, &mut plan, desired)?;

        tracing::info!(
            planned_resources = plan.changes.len(),
            creates,
            updates,
            deletes,
            no_ops,
            "Resource planning completed"
        );

        Ok(plan)
    }
}

/// Calculates the differences between two sets of resource attributes.
fn attribute_changes(
    current: &ResourceAttributes,
    desired: &ResourceAttributes,
    current_sensitive: &BTreeSet<String>,
    desired_sensitive: &BTreeSet<String>,
) -> Vec<AttributeChange> {
    let mut changes = Vec::new();

    // Find attributes that currently exist but have changed or disappeared.
    for (name, current_value) in current {
        let desired_value = desired.get(name);

        if desired_value != Some(current_value) {
            changes.push(AttributeChange {
                name: name.clone(),
                current: Some(current_value.clone()),
                desired: desired_value.cloned(),

                // An attribute is sensitive if either version marks it as sensitive.
                sensitive: current_sensitive.contains(name) || desired_sensitive.contains(name),
            });
        }
    }

    // Find attributes that exist in the desired configuration but not in current state.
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

    // Keep output deterministic regardless of the underlying map iteration order.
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
            attribute_references: Vec::new(),
            create_before_destroy: false,
            recreate: false,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        }
    }

    fn state(address: &str, attributes: Value) -> ResourceState {
        ResourceState {
            address: ResourceId(address.to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(attributes).unwrap(),
            create_before_destroy: false,
            provider: None,
            sensitive_attributes: BTreeSet::new(),
            provider_metadata: Default::default(),
            depends_on: Vec::new(),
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
    fn plan_marks_sensitive_changes_and_debug_redacts_values() {
        let secret = "planner-test-secret";
        let mut desired = definition("file.secret", json!({"password": secret}));
        desired.sensitive_attributes.insert("password".to_owned());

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
