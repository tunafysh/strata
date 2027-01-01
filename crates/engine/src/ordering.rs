use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use strata_core::resource::{ResourceDefinition, ResourceId, ResourceState};
use strata_planner::PlannerOperations;

use crate::engine::ExecutionChange;

pub(super) fn build_destroy_order(resources: &[ResourceState]) -> Result<BTreeMap<String, usize>> {
    let order = dependency_order(
        resources
            .iter()
            .map(|state| (&state.address, state.depends_on.as_slice())),
    )?;
    Ok(order
        .into_iter()
        .enumerate()
        .map(|(index, id)| (id.0, index))
        .collect())
}

pub(super) fn dependency_order<'a>(
    resources: impl IntoIterator<Item = (&'a ResourceId, &'a [ResourceId])>,
) -> Result<Vec<ResourceId>> {
    let entries = resources
        .into_iter()
        .map(|(address, dependencies)| (address.clone(), dependencies.to_vec()))
        .collect::<Vec<_>>();
    let indices = entries
        .iter()
        .enumerate()
        .map(|(index, (address, _))| (address.0.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    let mut dependents_remaining = vec![0usize; entries.len()];
    let mut dependencies_by_index = vec![Vec::new(); entries.len()];

    for (index, (_, dependencies)) in entries.iter().enumerate() {
        let mut seen = BTreeSet::new();
        for dependency in dependencies {
            if !seen.insert(dependency.0.as_str()) {
                continue;
            }
            if let Some(dependency_index) = indices.get(dependency.0.as_str()) {
                dependents_remaining[*dependency_index] += 1;
                dependencies_by_index[index].push(*dependency_index);
            }
        }
    }

    let mut ready = std::collections::VecDeque::new();
    for (index, count) in dependents_remaining.iter().enumerate() {
        if *count == 0 {
            ready.push_back(index);
        }
    }

    let mut ordered = Vec::with_capacity(entries.len());
    while let Some(index) = ready.pop_front() {
        ordered.push(entries[index].0.clone());
        for dependency_index in &dependencies_by_index[index] {
            dependents_remaining[*dependency_index] -= 1;
            if dependents_remaining[*dependency_index] == 0 {
                ready.push_back(*dependency_index);
            }
        }
    }
    if ordered.len() != entries.len() {
        let cycle_members = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| dependents_remaining[*index] > 0)
            .map(|(_, (address, _))| address.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("resource dependency cycle detected among: {cycle_members}");
    }
    Ok(ordered)
}

struct ApplyDependencyGraph {
    priorities: Vec<(usize, usize, usize)>,
    edges: Vec<BTreeSet<usize>>,
    indegree: Vec<usize>,
}

fn build_apply_dependency_graph(
    changes: &[ExecutionChange],
    desired: &[ResourceDefinition],
    resources: &[ResourceState],
) -> Result<ApplyDependencyGraph> {
    let desired_order = dependency_order_for_apply(desired.iter().map(|definition| {
        (
            &definition.definition.address,
            definition.definition.depends_on.as_slice(),
        )
    }))?
    .into_iter()
    .enumerate()
    .map(|(index, address)| (address.0, index))
    .collect::<BTreeMap<_, _>>();
    let destroy_order = build_destroy_order(resources)?;

    let desired_deps: BTreeMap<&str, &[ResourceId]> = desired
        .iter()
        .map(|definition| {
            (
                definition.definition.address.0.as_str(),
                definition.definition.depends_on.as_slice(),
            )
        })
        .collect();
    let current_deps: BTreeMap<&str, &[ResourceId]> = resources
        .iter()
        .map(|state| (state.address.0.as_str(), state.depends_on.as_slice()))
        .collect();

    let n = changes.len();
    let mut index_by_id = BTreeMap::new();
    for (index, planned) in changes.iter().enumerate() {
        index_by_id.insert(planned.change.resource_id.0.as_str(), index);
    }

    let priorities: Vec<(usize, usize, usize)> = changes
        .iter()
        .enumerate()
        .map(|(index, planned)| {
            let is_delete = planned.change.operation == PlannerOperations::Delete;
            if is_delete {
                (
                    1usize,
                    destroy_order
                        .get(&planned.change.resource_id.0)
                        .copied()
                        .unwrap_or(usize::MAX),
                    index,
                )
            } else {
                (
                    0usize,
                    desired_order
                        .get(&planned.change.resource_id.0)
                        .copied()
                        .unwrap_or(usize::MAX),
                    index,
                )
            }
        })
        .collect();

    let mut edges = vec![BTreeSet::<usize>::new(); n];
    let mut indegree = vec![0usize; n];
    let mut add_edge = |from: usize, to: usize| {
        if from != to && edges[from].insert(to) {
            indegree[to] += 1;
        }
    };

    for (index, planned) in changes.iter().enumerate() {
        let id = planned.change.resource_id.0.as_str();
        let is_delete = planned.change.operation == PlannerOperations::Delete;
        if !is_delete {
            if let Some(deps) = desired_deps.get(id) {
                for dep in *deps {
                    if let Some(&dep_index) = index_by_id.get(dep.0.as_str())
                        && changes[dep_index].change.operation != PlannerOperations::Delete
                    {
                        add_edge(dep_index, index);
                    }
                }
            }
            if let Some(old_deps) = current_deps.get(id) {
                for dep in *old_deps {
                    if let Some(&dep_index) = index_by_id.get(dep.0.as_str())
                        && changes[dep_index].change.operation == PlannerOperations::Delete
                        && !desired_deps
                            .get(id)
                            .is_some_and(|deps| deps.iter().any(|d| d == dep))
                    {
                        add_edge(index, dep_index);
                    }
                }
            }
        } else if let Some(old_deps) = current_deps.get(id) {
            for dep in *old_deps {
                if let Some(&dep_index) = index_by_id.get(dep.0.as_str()) {
                    let dep_change = &changes[dep_index].change;
                    if dep_change.operation == PlannerOperations::Delete
                        || (dep_change.operation == PlannerOperations::Replace
                            && !dep_change.create_before_destroy)
                    {
                        add_edge(index, dep_index);
                    }
                }
            }
        }
    }

    Ok(ApplyDependencyGraph {
        priorities,
        edges,
        indegree,
    })
}

pub(super) fn order_apply_changes(
    changes: &mut Vec<ExecutionChange>,
    desired: &[ResourceDefinition],
    resources: &[ResourceState],
) -> Result<()> {
    let n = changes.len();
    let ApplyDependencyGraph {
        priorities,
        edges,
        mut indegree,
    } = build_apply_dependency_graph(changes, desired, resources)?;

    let mut ready = BTreeSet::new();
    for (index, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.insert((priorities[index], index));
        }
    }

    let mut ordered_indices = Vec::with_capacity(n);
    while let Some((_, index)) = ready.pop_first() {
        ordered_indices.push(index);
        for &next in &edges[index] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.insert((priorities[next], next));
            }
        }
    }

    if ordered_indices.len() != n {
        bail!("resource apply ordering contains a dependency cycle");
    }

    let mut slots: Vec<Option<ExecutionChange>> = changes.drain(..).map(Some).collect();
    for index in ordered_indices {
        changes.push(slots[index].take().expect("each index visited once"));
    }
    Ok(())
}

fn dependency_order_for_apply<'a>(
    resources: impl IntoIterator<Item = (&'a ResourceId, &'a [ResourceId])>,
) -> Result<Vec<ResourceId>> {
    let entries = resources
        .into_iter()
        .map(|(address, dependencies)| (address.clone(), dependencies.to_vec()))
        .collect::<Vec<_>>();
    let indices = entries
        .iter()
        .enumerate()
        .map(|(index, (address, _))| (address.0.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    fn visit(
        index: usize,
        entries: &[(ResourceId, Vec<ResourceId>)],
        indices: &BTreeMap<&str, usize>,
        visited: &mut [bool],
        visiting: &mut [bool],
        output: &mut Vec<ResourceId>,
    ) -> Result<()> {
        if visited[index] {
            return Ok(());
        }
        if visiting[index] {
            bail!("resource dependency cycle detected");
        }
        visiting[index] = true;
        for dependency in &entries[index].1 {
            if let Some(dependency_index) = indices.get(dependency.0.as_str()) {
                visit(
                    *dependency_index,
                    entries,
                    indices,
                    visited,
                    visiting,
                    output,
                )?;
            }
        }
        visiting[index] = false;
        visited[index] = true;
        output.push(entries[index].0.clone());
        Ok(())
    }
    let mut visited = vec![false; entries.len()];
    let mut visiting = vec![false; entries.len()];
    let mut ordered = Vec::with_capacity(entries.len());
    for index in 0..entries.len() {
        visit(
            index,
            &entries,
            &indices,
            &mut visited,
            &mut visiting,
            &mut ordered,
        )?;
    }
    Ok(ordered)
}
