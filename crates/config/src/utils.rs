use std::{
    cell::RefCell, collections::{BTreeMap, BTreeSet}, fs, path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail};
use starlark::{
    eval::Evaluator,
    values::{Heap, Value, ValueLike as _, dict::DictRef, list::ListRef, none::NoneType},
};
use strata_core::{
    resource::{AttributeReference, ResourceAttributes, ResourceId},
    schema::{AttributeType, ProviderSchema, ResourceSchema},
};

use crate::structs::{
    DataValue, DataValueKind, DiagnosticSeverity, LocatedStarlarkError, ProviderContext,
    SensitiveString, SourcePosition, SourceRange, ValidationDiagnostic,
};

/// Parses a Starlark `depends_on` list into resource identifiers.
///
/// An omitted value produces an empty dependency list. Every supplied entry
/// must be a string containing a resource or data-source address.
pub fn parse_dependencies(value: Value<'_>) -> anyhow::Result<Vec<ResourceId>> {
    if value.is_none() {
        return Ok(Vec::new());
    }

    let list = ListRef::from_value(value)
        .ok_or_else(|| anyhow!("`depends_on` must be a list of addresses."))?;

    list.iter()
        .map(|value| {
            value
                .unpack_str()
                .map(|address| ResourceId(address.to_owned()))
                .ok_or_else(|| anyhow!("`depends_on` entries must be addresses."))
        })
        .collect()
}

pub(crate) fn provider_context<'a, 'v>(
    eval: &Evaluator<'v, 'a, '_>,
) -> anyhow::Result<&'a ProviderContext<'a>> {
    eval.extra
        .ok_or_else(|| anyhow!("Evaluator context was not supplied."))?
        .downcast_ref::<ProviderContext>()
        .ok_or_else(|| anyhow!("Invalid evaluator context."))
}

pub(crate) fn record_or_return_error(
    eval: &Evaluator<'_, '_, '_>,
    diagnostics: Option<&RefCell<Vec<ValidationDiagnostic>>>,
    result: anyhow::Result<()>,
) -> anyhow::Result<NoneType> {
    match result {
        Ok(()) => Ok(NoneType),
        Err(error) => {
            let Some(diagnostics) = diagnostics else {
                return Err(error);
            };
            diagnostics.borrow_mut().push(diagnostic_from_eval(
                eval,
                DiagnosticSeverity::Error,
                error.to_string(),
            ));
            Ok(NoneType)
        }
    }
}

pub(crate) fn find_provider_for_data_source<'a>(
    providers: &'a BTreeMap<String, ProviderSchema>,
    ty: &str,
) -> anyhow::Result<&'a ProviderSchema> {
    let matches: Vec<_> = providers
        .iter()
        .filter(|(_, p)| p.data_source_schemas.contains_key(ty))
        .collect();
    match matches.as_slice() {
        [] => bail!("No installed provider supports data source type `{ty}`."),
        [(_, p)] => Ok(*p),
        _ => bail!("Data source type `{ty}` is ambiguous."),
    }
}

pub(crate) fn find_provider_for_resource<'a>(
    providers: &'a BTreeMap<String, ProviderSchema>,
    ty: &str,
) -> anyhow::Result<&'a ProviderSchema> {
    let matches: Vec<_> = providers
        .iter()
        .filter(|(_, provider)| provider.resource_schemas.contains_key(ty))
        .collect();
    match matches.as_slice() {
        [] => bail!("No installed provider supports resource type `{ty}`."),
        [(_, provider)] => Ok(*provider),
        _ => {
            let provider_names = matches
                .iter()
                .map(|(provider_name, _)| provider_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Resource type `{ty}` is ambiguous; supported by multiple providers: {provider_names}."
            );
        }
    }
}

pub(crate) fn find_provider_by_name(
    providers: &BTreeMap<String, ProviderSchema>,
    name: &str,
) -> anyhow::Result<String> {
    let matches: Vec<_> = providers
        .iter()
        .filter(|(key, _)| {
            key.as_str() == name
                || key
                    .split('@')
                    .next()
                    .unwrap_or(key)
                    .rsplit('/')
                    .next()
                    .unwrap_or(key)
                    == name
        })
        .collect();

    match matches.as_slice() {
        [] => bail!("No installed provider named `{name}`."),
        [(provider_name, _)] => Ok((*provider_name).clone()),
        _ => {
            let names = matches
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            bail!("Provider name `{name}` is ambiguous: {names}.");
        }
    }
}

pub(crate) fn read_environment(name: &str) -> anyhow::Result<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        bail!("Invalid environment variable name `{name}`.");
    }

    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => {
            bail!("Environment variable `{name}` is not set.")
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("Environment variable `{name}` is not valid Unicode.")
        }
    }
}

pub(crate) fn validate_config<'v>(
    config: DictRef<'v>,
    schema: &ResourceSchema,
    heap: Heap<'v>,
) -> anyhow::Result<(
    ResourceAttributes,
    BTreeSet<String>,
    Vec<AttributeReference>,
)> {
    let (attributes, sensitive_attributes, attribute_references, errors) =
        collect_config_errors(config, schema, heap);
    if let Some(error) = errors.into_iter().next() {
        bail!("{error}");
    }
    Ok((attributes, sensitive_attributes, attribute_references))
}

pub(crate) fn collect_config_errors<'v>(
    config: DictRef<'v>,
    schema: &ResourceSchema,
    heap: Heap<'v>,
) -> (
    ResourceAttributes,
    BTreeSet<String>,
    Vec<AttributeReference>,
    Vec<String>,
) {
    let mut attributes = ResourceAttributes::new();
    let mut attribute_references = Vec::new();
    let mut sensitive_attributes = BTreeSet::new();
    let mut errors = Vec::new();

    for (key, value) in config.iter() {
        let Some(key) = key.unpack_str() else {
            errors.push("Resource configuration attribute names must be strings.".to_owned());
            continue;
        };
        let Some(attribute_schema) = schema.attributes.get(key) else {
            errors.push(format!("Unknown resource configuration attribute `{key}`."));
            continue;
        };
        let terraform_optional = attribute_schema
            .metadata
            .get("terraform_optional")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if attribute_schema.computed && !terraform_optional {
            errors.push(format!(
                "Computed attribute `{key}` cannot be set in resource configuration."
            ));
            continue;
        }

        let sensitive = match contains_sensitive_value(value, heap) {
            Ok(sensitive) => attribute_schema.sensitive || sensitive,
            Err(error) => {
                errors.push(error.to_string());
                continue;
            }
        };

        if sensitive {
            sensitive_attributes.insert(key.to_owned());
        }

        if let Some(data_value) = value.downcast_ref::<DataValue>() {
            if let DataValueKind::Resource {
                address,
                attribute_path,
            } = &data_value.kind
            {
                attribute_references.push(AttributeReference {
                    attribute: key.to_owned(),
                    resource: ResourceId(address.to_owned()),
                    attribute_path: attribute_path.clone(),
                });

                attributes.insert(key.to_owned(), serde_json::Value::Null);
                continue;
            }
        }
        let value = match value.to_json_value() {
            Ok(value) => value,
            Err(_) => {
                errors.push(format!(
                    "Resource configuration attribute `{key}` is not JSON-compatible."
                ));
                continue;
            }
        };
        if let Err(error) = validate_attribute_type(&value, &attribute_schema.attribute_type, key) {
            errors.push(error.to_string());
        }
        attributes.insert(key.to_owned(), value);
    }

    for (name, attribute_schema) in &schema.attributes {
        if attribute_schema.required && !attributes.contains_key(name) {
            errors.push(format!(
                "Required resource configuration attribute `{name}` is missing."
            ));
        }
    }

    (
        attributes,
        sensitive_attributes,
        attribute_references,
        errors,
    )
}

pub(crate) fn contains_sensitive_value<'v>(
    value: Value<'v>,
    heap: Heap<'v>,
) -> anyhow::Result<bool> {
    if SensitiveString::from_value(value).is_some() {
        return Ok(true);
    }

    if let Some(dict) = DictRef::from_value(value) {
        for (key, value) in dict.iter() {
            if contains_sensitive_value(key, heap)? || contains_sensitive_value(value, heap)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    if matches!(value.get_type(), "list" | "tuple") {
        for item in value.iterate(heap).map_err(|error| anyhow!("{error}"))? {
            if contains_sensitive_value(item, heap)? {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

pub(crate) fn validate_attribute_type(
    value: &serde_json::Value,
    attribute_type: &AttributeType,
    path: &str,
) -> anyhow::Result<()> {
    let mismatch = || {
        anyhow!(
            "Resource configuration attribute `{path}` must be of type {}.",
            attribute_type_name(attribute_type)
        )
    };

    match attribute_type {
        AttributeType::Dynamic => Ok(()),
        AttributeType::String if value.is_string() => Ok(()),
        AttributeType::Number if value.is_number() => Ok(()),
        AttributeType::Boolean if value.is_boolean() => Ok(()),
        AttributeType::List(element_type) => {
            let values = value.as_array().ok_or_else(mismatch)?;
            for (index, value) in values.iter().enumerate() {
                validate_attribute_type(value, element_type, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        AttributeType::Map(value_type) => {
            let values = value.as_object().ok_or_else(mismatch)?;
            for (key, value) in values {
                validate_attribute_type(value, value_type, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        AttributeType::Object(fields) => {
            let values = value.as_object().ok_or_else(mismatch)?;
            for (key, value) in values {
                let field_type = fields.get(key).ok_or_else(|| {
                    anyhow!(
                        "Unknown object field `{key}` in resource configuration attribute `{path}`."
                    )
                })?;
                validate_attribute_type(value, field_type, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        _ => Err(mismatch()),
    }
}

pub(crate) fn attribute_type_name(attribute_type: &AttributeType) -> &'static str {
    match attribute_type {
        AttributeType::String => "string",
        AttributeType::Number => "number",
        AttributeType::Boolean => "boolean",
        AttributeType::List(_) => "list",
        AttributeType::Map(_) => "map",
        AttributeType::Object(_) => "object",
        AttributeType::Dynamic => "dynamic",
    }
}

pub(crate) fn diagnostic_from_eval(
    eval: &Evaluator<'_, '_, '_>,
    severity: DiagnosticSeverity,
    message: String,
) -> ValidationDiagnostic {
    let location = eval.call_stack_top_location();
    let (file, range) = match location {
        Some(location) => {
            let span = location.resolve_span();
            (
                PathBuf::from(location.filename()),
                SourceRange {
                    start: SourcePosition {
                        line: span.begin.line,
                        column: span.begin.column,
                    },
                    end: SourcePosition {
                        line: span.end.line,
                        column: span.end.column,
                    },
                },
            )
        }
        None => (PathBuf::from("main.strata"), SourceRange::default()),
    };
    ValidationDiagnostic {
        file,
        range,
        severity,
        message,
    }
}

pub(crate) fn diagnostic_from_error(
    error: &anyhow::Error,
    fallback_file: &Path,
) -> ValidationDiagnostic {
    let located = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<LocatedStarlarkError>());
    let (file, range) = match located {
        Some(located) => (located.file.clone(), located.range),
        None => (fallback_file.to_path_buf(), SourceRange::default()),
    };
    ValidationDiagnostic {
        file,
        range,
        severity: DiagnosticSeverity::Error,
        message: located.map_or_else(|| error.to_string(), |located| located.message.clone()),
    }
}

pub fn is_relative_within_root(path: &Path) -> bool {
    !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

pub fn resolve_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if !is_relative_within_root(path) {
        bail!(
            "Starlark module path `{}` must stay within the project root",
            path.display()
        );
    }

    let resolved = fs::canonicalize(root.join(path))
        .with_context(|| format!("failed to resolve Starlark module `{}`", path.display()))?;

    if !resolved.starts_with(root) {
        bail!(
            "Starlark module path `{}` must stay within the project root",
            path.display()
        );
    }

    Ok(resolved)
}

pub fn display_module_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}