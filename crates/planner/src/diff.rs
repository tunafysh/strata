use std::{collections::BTreeSet, fmt};

use serde_json::Value;
use strata_core::resource::ResourceAttributes;

/// Describes the difference between one current and desired attribute value.
#[derive(Clone, PartialEq)]
pub struct AttributeChange {
    pub name: String,
    pub current: Option<Value>,
    pub desired: Option<Value>,
    pub sensitive: bool,
}

/// Prevents sensitive values from appearing in debug output.
impl fmt::Debug for AttributeChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const REDACTED: &str = "(sensitive value)";

        let redact = |value: &Option<Value>| {
            if self.sensitive {
                value.as_ref().map(|_| Value::String(REDACTED.to_owned()))
            } else {
                value.clone()
            }
        };

        formatter
            .debug_struct("AttributeChange")
            .field("name", &self.name)
            .field("current", &redact(&self.current))
            .field("desired", &redact(&self.desired))
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

/// Calculates the differences between two sets of resource attributes.
///
/// An attribute is included if its value was added, removed, or changed.
/// Sensitivity is preserved if either side marks the attribute as sensitive.
pub(super) fn attribute_changes(
    current: &ResourceAttributes,
    desired: &ResourceAttributes,
    current_sensitive: &BTreeSet<String>,
    desired_sensitive: &BTreeSet<String>,
) -> Vec<AttributeChange> {
    // Using a BTreeSet gives us deterministic output without a separate sort.
    let names: BTreeSet<&String> = current.keys().chain(desired.keys()).collect();

    names
        .into_iter()
        .filter_map(|name| {
            let current_value = current.get(name);
            let desired_value = desired.get(name);

            // Unchanged attributes don't belong in the plan.
            if current_value == desired_value {
                return None;
            }

            Some(AttributeChange {
                name: name.clone(),
                current: current_value.cloned(),
                desired: desired_value.cloned(),
                sensitive: current_sensitive.contains(name) || desired_sensitive.contains(name),
            })
        })
        .collect()
}
