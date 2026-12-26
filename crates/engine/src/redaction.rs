use std::collections::BTreeSet;

use serde_json::{Map, Value};
use strata_core::resource::OperationInput;

pub(super) fn sensitive_values_from_input(input: &OperationInput) -> Vec<String> {
    let mut values = Vec::new();
    match input {
        OperationInput::Create { definition } => {
            collect_sensitive_values(
                &definition.attributes,
                &definition.sensitive_attributes,
                &mut values,
            );
        }
        OperationInput::Update { current, desired } => {
            collect_sensitive_values(
                &current.attributes,
                &current.sensitive_attributes,
                &mut values,
            );
            collect_sensitive_values(
                &desired.attributes,
                &desired.sensitive_attributes,
                &mut values,
            );
        }
        OperationInput::Delete { state } => {
            collect_sensitive_values(&state.attributes, &state.sensitive_attributes, &mut values);
        }
        OperationInput::Read { .. } => {}
    }

    values
}

pub(super) fn sensitive_values_from_attributes(
    attributes: &Map<String, Value>,
    sensitive: &BTreeSet<String>,
) -> Vec<String> {
    let mut values = Vec::new();
    collect_sensitive_values(attributes, sensitive, &mut values);
    values
}

fn collect_sensitive_values(
    attributes: &Map<String, Value>,
    sensitive: &BTreeSet<String>,
    values: &mut Vec<String>,
) {
    for name in sensitive {
        if let Some(value) = attributes.get(name) {
            append_sensitive_value(value, values);
        }
    }
}

fn append_sensitive_value(value: &Value, sensitive_values: &mut Vec<String>) {
    let encoded = value.to_string();
    if !encoded.is_empty() && !sensitive_values.contains(&encoded) {
        sensitive_values.push(encoded);
    }

    match value {
        Value::String(value) => {
            if !value.is_empty() && !sensitive_values.contains(value) {
                sensitive_values.push(value.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                append_sensitive_value(item, sensitive_values);
            }
        }
        Value::Object(object_values) => {
            for item in object_values.values() {
                append_sensitive_value(item, sensitive_values);
            }
        }
        _ => {}
    }
}

pub(super) fn redact_sensitive_values(message: &str, values: &[String]) -> String {
    let mut values = values.to_vec();
    values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    values.iter().fold(message.to_owned(), |message, value| {
        message.replace(value, "(sensitive value)")
    })
}
