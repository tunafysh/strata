use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use petgraph::graph::DiGraph;
use strata_core::resource::{ResourceDefinition, ResourceState};

use super::{Plan, PlannerOperations};

/// Orders planned resource changes according to their dependencies.
///
/// Creation and update operations are ordered dependency-first, while
/// deletion operations are ordered dependent-first. Replacement ordering
/// follows the `create_before_destroy` lifecycle setting.
///
/// The dependency graph is built from both the desired configuration and
/// the current state:
/// - Desired definitions provide dependencies for create, update and no-op.
/// - Current state provides dependencies for delete.
///
/// A dependency cycle results in an error identifying a resource involved
/// in the cycle.
pub(super) fn order(
    plan: &mut Plan,
    desired: &[ResourceDefinition],
    current: &[ResourceState],
) -> Result<()> {
    let mut graph = DiGraph::<usize, ()>::new();
    let mut nodes = HashMap::with_capacity(plan.changes.len());

    // Create a graph node for every planned change.
    for (index, change) in plan.changes.iter().enumerate() {
        let node = graph.add_node(index);

        if nodes.insert(change.resource_id.clone(), node).is_some() {
            bail!("Duplicate planned resource `{}`", change.resource_id);
        }
    }

    // Index both configuration and state so dependencies can be resolved
    // without repeatedly scanning their respective collections.
    let desired_by_id: HashMap<_, _> = desired
        .iter()
        .map(|resource| (&resource.definition.address, &resource.definition))
        .collect();

    let current_by_id: HashMap<_, _> = current
        .iter()
        .map(|state| (&state.address, state))
        .collect();

    for change in &plan.changes {
        let resource = nodes.get(&change.resource_id).ok_or_else(|| {
            anyhow!(
                "Resource `{}` has no corresponding graph node",
                change.resource_id
            )
        })?;

        // Select the appropriate dependency source and edge direction
        // based on the operation being performed.
        let (dependencies, reverse) = match change.operation {
            PlannerOperations::Create | PlannerOperations::Update | PlannerOperations::NoOp => {
                let definition = desired_by_id.get(&change.resource_id).ok_or_else(|| {
                    anyhow!("Missing desired definition for `{}`", change.resource_id)
                })?;

                (&definition.depends_on, false)
            }

            PlannerOperations::Delete => {
                let state = current_by_id
                    .get(&change.resource_id)
                    .ok_or_else(|| anyhow!("Missing current state for `{}`", change.resource_id))?;

                (&state.depends_on, true)
            }

            PlannerOperations::Replace => {
                let definition = desired_by_id.get(&change.resource_id).ok_or_else(|| {
                    anyhow!(
                        "Missing desired definition for replacement `{}`",
                        change.resource_id
                    )
                })?;

                (&definition.depends_on, !change.create_before_destroy)
            }
        };

        // Dependencies must precede their dependents during creation,
        // but dependents must precede their dependencies during deletion.
        for dependency in dependencies {
            let dependency_node = nodes.get(dependency).ok_or_else(|| {
                anyhow!(
                    "Dependency `{}` of resource `{}` is not in the plan",
                    dependency,
                    change.resource_id
                )
            })?;

            if reverse {
                graph.add_edge(*resource, *dependency_node, ());
            } else {
                graph.add_edge(*dependency_node, *resource, ());
            }
        }
    }

    // Stable Kahn topological ordering preserves the existing plan order for
    // independent resources while respecting dependency edges.
    let mut remaining_incoming = HashMap::<petgraph::graph::NodeIndex, usize>::new();
    let mut ready = Vec::new();
    for node in graph.node_indices() {
        let incoming = graph
            .neighbors_directed(node, petgraph::Direction::Incoming)
            .count();
        remaining_incoming.insert(node, incoming);
        if incoming == 0 {
            ready.push(node);
        }
    }

    let mut remaining = HashSet::new();
    for node in graph.node_indices() {
        remaining.insert(node);
    }

    let mut ordered = Vec::with_capacity(graph.node_count());
    while !ready.is_empty() {
        ready.sort_by_key(|node| graph[*node]);
        let node = ready.remove(0);
        remaining.remove(&node);
        ordered.push(node);

        let mut successors = graph
            .neighbors_directed(node, petgraph::Direction::Outgoing)
            .collect::<Vec<_>>();
        successors.sort_by_key(|successor| graph[*successor]);
        for successor in successors {
            let Some(incoming) = remaining_incoming.get_mut(&successor) else {
                bail!("internal planner ordering state is missing graph node `{successor:?}`");
            };
            *incoming -= 1;
            if *incoming == 0 {
                ready.push(successor);
            }
        }
    }

    if !remaining.is_empty() {
        let node = *remaining
            .iter()
            .next()
            .expect("remaining graph nodes are not empty");
        let index = graph[node];
        bail!(
            "Dependency cycle detected involving resource `{}`",
            plan.changes[index].resource_id
        );
    }

    // Replace the original plan order with the dependency-resolved order.
    plan.changes = ordered
        .into_iter()
        .map(|node| plan.changes[graph[node]].clone())
        .collect();

    Ok(())
}
