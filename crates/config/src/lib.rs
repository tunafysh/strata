use allocative::Allocative;
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use starlark::{
    any::ProvidesStaticType,
    environment::{FrozenModule, Globals, GlobalsBuilder, Module},
    eval::{Evaluator, ReturnFileLoader},
    starlark_module, starlark_simple_value,
    syntax::{AstModule, Dialect},
    values::{
        FrozenHeapName, Heap, StarlarkValue, Value, ValueLike, dict::DictRef, list::ListRef,
        none::NoneType, starlark_value,
    },
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt, fs,
    path::{Component, Path, PathBuf},
};
use strata_core::{
    resource::{ResourceAttributes, ResourceDefinition, ResourceId, ResourceType},
    schema::{AttributeType, ProviderSchema, ResourceSchema},
};

mod utils;

/// Severity level attached to a [`ValidationDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
}

/// Zero-based line and column offset within a Starlark source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourcePosition {
    pub line: usize,
    pub column: usize,
}

/// Half-open source span bounded by start and end [`SourcePosition`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourceRange {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

/// Diagnostic produced while parsing, loading, or validating Starlark configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationDiagnostic {
    pub file: PathBuf,
    pub range: SourceRange,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

#[derive(ProvidesStaticType)]
struct ProviderContext<'a> {
    root: &'a Path,
    providers: &'a BTreeMap<String, ProviderSchema>,
    resources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
    data_sources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
    known_data_sources: &'a RefCell<BTreeSet<String>>,
    data_source_results: &'a BTreeMap<String, serde_json::Value>,
    collect_only: bool,
    provider_configs: &'a RefCell<BTreeMap<String, serde_json::Value>>,
    generated_files: &'a RefCell<BTreeMap<PathBuf, String>>,
    diagnostics: Option<&'a RefCell<Vec<ValidationDiagnostic>>>,
}

#[derive(Allocative, ProvidesStaticType, Serialize)]
#[serde(transparent)]
struct SensitiveString(String);

impl fmt::Debug for SensitiveString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SensitiveString((sensitive value))")
    }
}

impl fmt::Display for SensitiveString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("(sensitive value)")
    }
}

starlark_simple_value!(SensitiveString);

#[derive(Allocative, ProvidesStaticType, Serialize)]
struct DataValue {
    schema_types: BTreeMap<String, Vec<String>>,
    declared: BTreeSet<String>,
    results: BTreeMap<String, String>,
    collect_only: bool,
    kind: DataValueKind,
}

#[derive(Allocative, Debug, ProvidesStaticType, Serialize)]
enum DataValueKind {
    Root,
    Type(String),
    Attributes { path: String, json: String },
}

impl fmt::Display for DataValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("data source mapping")
    }
}

impl fmt::Debug for DataValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DataValue((provider result))")
    }
}

starlark_simple_value!(DataValue);

#[starlark_value(type = "data_namespace")]
impl<'v> StarlarkValue<'v> for DataValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        self.at(heap.alloc(attribute), heap).ok()
    }

    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let key = index.unpack_str().ok_or_else(|| {
            starlark::Error::new_other(anyhow!("Data source keys must be strings."))
        })?;
        match &self.kind {
            DataValueKind::Root => {
                if !self.schema_types.contains_key(key) {
                    return Err(starlark::Error::new_other(anyhow!(
                        "Unknown data source type `{key}`."
                    )));
                }
                Ok(heap.alloc(DataValue {
                    schema_types: self.schema_types.clone(),
                    declared: self.declared.clone(),
                    results: self.results.clone(),
                    collect_only: self.collect_only,
                    kind: DataValueKind::Type(key.to_owned()),
                }))
            }
            DataValueKind::Type(ty) => {
                let address = format!("{ty}.{key}");
                let schema = self.schema_types.get(ty).expect("type checked at root");
                let Some(json) = self.results.get(&address) else {
                    if self.collect_only {
                        let placeholder = serde_json::Value::Object(
                            schema
                                .iter()
                                .map(|name| {
                                    (name.clone(), serde_json::Value::String(String::new()))
                                })
                                .collect(),
                        );
                        return Ok(heap.alloc(DataValue {
                            schema_types: self.schema_types.clone(),
                            declared: self.declared.clone(),
                            results: self.results.clone(),
                            collect_only: true,
                            kind: DataValueKind::Attributes {
                                path: address,
                                json: placeholder.to_string(),
                            },
                        }));
                    }
                    let message = if self.declared.contains(&address) {
                        format!("Data source `{address}` is unresolved.")
                    } else {
                        format!("Unknown data source name `{key}` for type `{ty}`.")
                    };
                    return Err(starlark::Error::new_other(anyhow!(message)));
                };
                Ok(heap.alloc(DataValue {
                    schema_types: self.schema_types.clone(),
                    declared: self.declared.clone(),
                    results: self.results.clone(),
                    collect_only: self.collect_only,
                    kind: DataValueKind::Attributes {
                        path: address,
                        json: json.clone(),
                    },
                }))
            }
            DataValueKind::Attributes { path, json } => {
                let value: serde_json::Value = serde_json::from_str(json)
                    .map_err(|e| starlark::Error::new_other(anyhow!(e)))?;
                let object = value.as_object().ok_or_else(|| {
                    starlark::Error::new_other(anyhow!(
                        "Data source result `{path}` is not an object."
                    ))
                })?;
                let value = object.get(key).ok_or_else(|| {
                    starlark::Error::new_other(anyhow!(
                        "Data source result `{path}` has no attribute `{key}`."
                    ))
                })?;
                if value.is_object() {
                    return Ok(heap.alloc(DataValue {
                        schema_types: self.schema_types.clone(),
                        declared: self.declared.clone(),
                        results: self.results.clone(),
                        collect_only: self.collect_only,
                        kind: DataValueKind::Attributes {
                            path: format!("{path}.{key}"),
                            json: value.to_string(),
                        },
                    }));
                }
                Ok(heap.alloc(value.clone()))
            }
        }
    }

    fn set_at(&self, _index: Value<'v>, _new_value: Value<'v>) -> starlark::Result<()> {
        Err(starlark::Error::new_other(anyhow!(
            "Resolved data source results are read-only."
        )))
    }
}

#[starlark_value(type = "sensitive_string")]
impl<'v> StarlarkValue<'v> for SensitiveString {
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let rhs = if let Some(rhs) = rhs.unpack_str() {
            rhs.to_owned()
        } else {
            rhs.downcast_ref::<Self>()?.0.clone()
        };
        Some(Ok(heap.alloc(Self(format!("{}{rhs}", self.0)))))
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let lhs = lhs.unpack_str()?;
        Some(Ok(heap.alloc(Self(format!("{lhs}{}", self.0)))))
    }
}

fn provider_context<'a, 'v>(
    eval: &Evaluator<'v, 'a, '_>,
) -> anyhow::Result<&'a ProviderContext<'a>> {
    eval.extra
        .ok_or_else(|| anyhow!("Evaluator context was not supplied."))?
        .downcast_ref::<ProviderContext>()
        .ok_or_else(|| anyhow!("Invalid evaluator context."))
}

fn record_or_return_error(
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

fn find_provider_for_data_source<'a>(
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

fn find_provider_for_resource<'a>(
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

fn find_provider_by_name(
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

#[starlark_module]
fn strata_globals(builder: &mut GlobalsBuilder) {
    fn data_source<'v>(
        #[starlark(require = pos)] ty: String,
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        #[starlark(default = NoneType)] depends_on: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;
        let result = (|| -> anyhow::Result<()> {
            let provider = find_provider_for_data_source(context.providers, &ty)?;
            let (attributes, sensitive_attributes) =
                validate_config(config, &provider.data_source_schemas[&ty], eval.heap())?;
            let dependencies = utils::parse_dependencies(depends_on)?;
            let address = format!("{ty}.{name}");
            let definition = ResourceDefinition {
                address: ResourceId(address.clone()),
                resource_type: ResourceType(ty),
                attributes,
                create_before_destroy: false,
                recreate: false, // data sources dont need to be recreated imo... might change in the future.
                depends_on: dependencies,
                sensitive_attributes,
            };
            let mut sources = context
                .data_sources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Data source registry is already borrowed."))?;
            if sources.insert(address.clone(), definition).is_some() {
                bail!("Duplicate data source address `{address}`.");
            }
            context.known_data_sources.borrow_mut().insert(address);
            Ok(())
        })();
        record_or_return_error(eval, context.diagnostics, result)
    }

    fn provider<'v>(
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,

        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;
        let result = (|| -> anyhow::Result<()> {
            // Resolve the provider by exact key or short name.
            let provider_name = find_provider_by_name(context.providers, &name)?;

            // Convert the Starlark dictionary into a JSON object.
            let mut values = serde_json::Map::new();

            for (key, value) in config.iter() {
                let key = key
                    .unpack_str()
                    .ok_or_else(|| anyhow!("Provider configuration keys must be strings."))?;

                if values.contains_key(key) {
                    bail!("Duplicate provider configuration key `{key}`.");
                }

                let value = value.to_json_value().map_err(|_| {
                    anyhow!("Provider configuration attribute `{key}` is not JSON-compatible.")
                })?;

                values.insert(key.to_owned(), value);
            }

            let config = serde_json::Value::Object(values);

            // Register the configuration.
            let mut configs = context
                .provider_configs
                .try_borrow_mut()
                .map_err(|_| anyhow!("Provider configuration registry is already borrowed."))?;

            if configs.contains_key(&provider_name) {
                bail!("Provider `{provider_name}` is already configured.");
            }

            configs.insert(provider_name, config);

            Ok(())
        })();

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn resource<'v>(
        #[starlark(require = pos)] ty: String,
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        #[starlark(default = NoneType)] depends_on: Value<'v>,
        #[starlark(default = false)] create_before_destroy: bool,
        #[starlark(default = false)] recreate: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let provider = find_provider_for_resource(context.providers, &ty)?;
            let schema = &provider.resource_schemas[&ty];
            let (attributes, sensitive_attributes) = if context.collect_only {
                (ResourceAttributes::new(), BTreeSet::new())
            } else if context.diagnostics.is_some() {
                let (attributes, sensitive_attributes, errors) =
                    collect_config_errors(config, schema, eval.heap());
                if !errors.is_empty() {
                    if let Some(diagnostics) = context.diagnostics {
                        diagnostics
                            .borrow_mut()
                            .extend(errors.into_iter().map(|message| {
                                diagnostic_from_eval(eval, DiagnosticSeverity::Error, message)
                            }));
                    }
                    return Ok(());
                }
                (attributes, sensitive_attributes)
            } else {
                validate_config(config, schema, eval.heap())?
            };
            let address = format!("{ty}.{name}");
            let depends_on = if depends_on.is_none() {
                Vec::new()
            } else {
                let list = ListRef::from_value(depends_on)
                    .ok_or_else(|| anyhow!("`depends_on` must be a list of resource addresses."))?;
                list.iter()
                    .map(|value| {
                        value
                            .unpack_str()
                            .map(|address| ResourceId(address.to_owned()))
                            .ok_or_else(|| {
                                anyhow!("`depends_on` entries must be resource addresses.")
                            })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
            };
            let definition = ResourceDefinition {
                address: ResourceId(address.clone()),
                resource_type: ResourceType(ty),
                attributes,
                create_before_destroy,
                recreate,
                depends_on,
                sensitive_attributes,
            };

            let mut resources = context
                .resources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Resource registry is already mutably borrowed."))?;
            if resources.contains_key(&address) {
                bail!("Duplicate resource address `{address}`.");
            }
            resources.insert(address, definition);
            Ok(())
        })();

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn file<'v>(
        #[starlark(require = pos)] path: String,
        #[starlark(require = pos)] content: String,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let relative = Path::new(&path);

            if path.is_empty() || !is_relative_within_root(relative) {
                bail!("Generated file path `{path}` must stay within the project root.");
            }

            let destination = context.root.join(relative);

            // Check the nearest existing ancestor to prevent symlink escapes.
            let mut ancestor = destination.as_path();

            while !ancestor.exists() {
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| anyhow!("Invalid generated file path `{path}`."))?;
            }

            let resolved = fs::canonicalize(ancestor)
                .with_context(|| format!("Failed to resolve generated file path `{path}`."))?;

            if !resolved.starts_with(context.root) {
                bail!("Generated file path `{path}` must stay within the project root.");
            }

            let mut files = context
                .generated_files
                .try_borrow_mut()
                .map_err(|_| anyhow!("Generated file registry is already borrowed."))?;

            if files.contains_key(relative) {
                bail!("Generated file `{path}` is already declared.");
            }

            files.insert(relative.to_path_buf(), content);

            Ok(())
        })();

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn template<'v>(
        #[starlark(require = pos)] source: String,
        #[starlark(require = pos)] variables: DictRef<'v>,
    ) -> anyhow::Result<String> {
        let mut values = serde_json::Map::new();

        for (key, value) in variables.iter() {
            let key = key
                .unpack_str()
                .ok_or_else(|| anyhow!("Template variable names must be strings."))?;

            let value = value.to_json_value().map_err(|error| {
                anyhow!("Template variable `{key}` is not JSON-compatible: {error}")
            })?;

            values.insert(key.to_owned(), value);
        }

        let context = tera::Context::from_serialize(&values)
            .context("Failed to construct template context.")?;

        tera::Tera::one_off(&source, &context, false).context("Failed to render template.")
    }

    fn env(#[starlark(require = pos)] name: String) -> anyhow::Result<String> {
        read_environment(&name)
    }

    fn secret(#[starlark(require = pos)] name: String) -> anyhow::Result<SensitiveString> {
        read_environment(&name).map(SensitiveString)
    }
}

fn read_environment(name: &str) -> anyhow::Result<String> {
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

fn validate_config<'v>(
    config: DictRef<'v>,
    schema: &ResourceSchema,
    heap: Heap<'v>,
) -> anyhow::Result<(ResourceAttributes, BTreeSet<String>)> {
    let (attributes, sensitive_attributes, errors) = collect_config_errors(config, schema, heap);
    if let Some(error) = errors.into_iter().next() {
        bail!("{error}");
    }
    Ok((attributes, sensitive_attributes))
}

fn collect_config_errors<'v>(
    config: DictRef<'v>,
    schema: &ResourceSchema,
    heap: Heap<'v>,
) -> (ResourceAttributes, BTreeSet<String>, Vec<String>) {
    let mut attributes = ResourceAttributes::new();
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
        if sensitive {
            sensitive_attributes.insert(key.to_owned());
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

    (attributes, sensitive_attributes, errors)
}

fn contains_sensitive_value<'v>(value: Value<'v>, heap: Heap<'v>) -> anyhow::Result<bool> {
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

fn validate_attribute_type(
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

fn attribute_type_name(attribute_type: &AttributeType) -> &'static str {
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

fn diagnostic_from_eval(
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

fn diagnostic_from_error(error: &anyhow::Error, fallback_file: &Path) -> ValidationDiagnostic {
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

#[derive(Debug)]
struct LocatedStarlarkError {
    file: PathBuf,
    range: SourceRange,
    message: String,
}

impl LocatedStarlarkError {
    fn new(error: starlark::Error) -> Self {
        error.span().map_or_else(
            || Self {
                file: PathBuf::from("main.strata"),
                range: SourceRange::default(),
                message: error.to_string(),
            },
            |span| Self::at_span(span, error.to_string()),
        )
    }

    fn at_span(span: &starlark::codemap::FileSpan, message: String) -> Self {
        let resolved = span.resolve_span();
        Self {
            file: PathBuf::from(span.filename()),
            range: SourceRange {
                start: SourcePosition {
                    line: resolved.begin.line,
                    column: resolved.begin.column,
                },
                end: SourcePosition {
                    line: resolved.end.line,
                    column: resolved.end.column,
                },
            },
            message,
        }
    }
}

impl fmt::Display for LocatedStarlarkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LocatedStarlarkError {}

/// Evaluates `.strata` Starlark modules against installed provider schemas and collects
/// declared resources, provider configurations, and generated files.
#[derive(Debug)]
pub struct StarlarkEngine {
    globals: Globals,
    root: PathBuf,
    providers: BTreeMap<String, ProviderSchema>,
    resources: RefCell<BTreeMap<String, ResourceDefinition>>,
    data_sources: RefCell<BTreeMap<String, ResourceDefinition>>,
    known_data_sources: RefCell<BTreeSet<String>>,
    data_source_results: RefCell<BTreeMap<String, serde_json::Value>>,
    collect_only: std::cell::Cell<bool>,
    provider_configs: RefCell<BTreeMap<String, serde_json::Value>>,
    generated_files: RefCell<BTreeMap<PathBuf, String>>,
}

impl StarlarkEngine {
    /// Creates an engine rooted at `.` with no provider schemas.
    pub fn new() -> Self {
        Self::with_root(".")
    }

    /// Creates an engine rooted at `root` with no provider schemas.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self::with_root_and_providers(root, BTreeMap::new())
    }

    /// Creates an engine rooted at `.` with preloaded `providers`.
    pub fn with_providers(providers: BTreeMap<String, ProviderSchema>) -> Self {
        Self::with_root_and_providers(".", providers)
    }

    /// Creates an engine rooted at `root` and registers Strata's built-in Starlark globals.
    pub fn with_root_and_providers(
        root: impl Into<PathBuf>,
        providers: BTreeMap<String, ProviderSchema>,
    ) -> Self {
        let globals = GlobalsBuilder::standard().with(strata_globals).build();
        Self {
            root: root.into(),
            globals,
            providers,
            generated_files: RefCell::new(BTreeMap::new()),
            provider_configs: RefCell::new(BTreeMap::new()),
            resources: RefCell::new(BTreeMap::new()),
            data_sources: RefCell::new(BTreeMap::new()),
            known_data_sources: RefCell::new(BTreeSet::new()),
            data_source_results: RefCell::new(BTreeMap::new()),
            collect_only: std::cell::Cell::new(false),
        }
    }

    /// Returns a snapshot of all resources registered by the last evaluation.
    pub fn resource_definitions(&self) -> Vec<ResourceDefinition> {
        self.resources.borrow().values().cloned().collect()
    }

    pub fn data_source_definitions(&self) -> Vec<ResourceDefinition> {
        self.data_sources.borrow().values().cloned().collect()
    }

    /// Collects data-source declarations without requiring resolved results.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn collect_data_sources(&self) -> Result<()> {
        self.known_data_sources.borrow_mut().clear();
        self.collect_only.set(true);

        let result = self.parse().map(|_| ());

        self.collect_only.set(false);
        result
    }
    pub fn set_data_source_results(&self, results: BTreeMap<String, serde_json::Value>) {
        *self.data_source_results.borrow_mut() = results;
    }

    /// Parses and evaluates `main.strata` under the project root.
    pub fn parse(&self) -> Result<FrozenModule> {
        self.parse_file("main.strata")
    }

    fn reset_state(&self) {
        self.resources.borrow_mut().clear();
        self.data_sources.borrow_mut().clear();
        self.provider_configs.borrow_mut().clear();
        self.generated_files.borrow_mut().clear();
    }

    pub fn provider_configurations(&self) -> BTreeMap<String, serde_json::Value> {
        self.provider_configs.borrow().clone()
    }

    /// Parses and evaluates `path` relative to the project root, failing on the first error.
    #[tracing::instrument(
        level = "debug",
        skip(self, path),
        fields(entry = %path.as_ref().display())
    )]
    pub fn parse_file(&self, path: impl AsRef<Path>) -> Result<FrozenModule> {
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("failed to resolve project root `{}`", self.root.display()))?;
        let entry = resolve_path(&root, path.as_ref())?;
        self.reset_state();
        let data_source_results = self.data_source_results.borrow();
        let context = ProviderContext {
            root: &root,
            providers: &self.providers,
            resources: &self.resources,
            data_sources: &self.data_sources,
            known_data_sources: &self.known_data_sources,
            data_source_results: &data_source_results,
            collect_only: self.collect_only.get(),
            provider_configs: &self.provider_configs,
            generated_files: &self.generated_files,
            diagnostics: None,
        };

        let module = self.evaluate_module(
            &root,
            &entry,
            &context,
            &mut Vec::new(),
            &mut HashMap::new(),
            None,
        )?;
        tracing::debug!(
            resources = self.resources.borrow().len(),
            provider_configs = self.provider_configs.borrow().len(),
            generated_files = self.generated_files.borrow().len(),
            "Parsed Starlark configuration"
        );
        Ok(module)
    }

    /// Evaluates `path` in diagnostic-collection mode, optionally substituting `source` from memory.
    pub fn analyze_file(
        &self,
        path: impl AsRef<Path>,
        source: Option<&str>,
    ) -> Vec<ValidationDiagnostic> {
        let source_override = source.map(|source| (path.as_ref().to_path_buf(), source.to_owned()));
        self.analyze_file_with_sources(path.as_ref(), source_override.as_slice())
    }

    /// Evaluates `path` and its `load()` dependencies using unsaved in-memory `sources` overrides,
    /// accumulating schema and evaluation errors instead of aborting on the first global call failure.
    #[tracing::instrument(
        level = "debug",
        skip(self, path, sources),
        fields(entry = %path.as_ref().display(), overlay_count = sources.len())
    )]
    pub fn analyze_file_with_sources(
        &self,
        path: impl AsRef<Path>,
        sources: &[(PathBuf, String)],
    ) -> Vec<ValidationDiagnostic> {
        let mut diagnostics = Vec::new();
        let root = match fs::canonicalize(&self.root) {
            Ok(root) => root,
            Err(error) => {
                diagnostics.push(ValidationDiagnostic {
                    file: path.as_ref().to_path_buf(),
                    range: SourceRange::default(),
                    severity: DiagnosticSeverity::Error,
                    message: format!(
                        "failed to resolve project root `{}`: {error}",
                        self.root.display()
                    ),
                });
                return diagnostics;
            }
        };
        let entry = match resolve_path(&root, path.as_ref()) {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(ValidationDiagnostic {
                    file: path.as_ref().to_path_buf(),
                    range: SourceRange::default(),
                    severity: DiagnosticSeverity::Error,
                    message: error.to_string(),
                });
                return diagnostics;
            }
        };
        self.reset_state();
        let data_source_results = self.data_source_results.borrow();
        let collector = RefCell::new(Vec::new());
        let context = ProviderContext {
            root: &root,
            providers: &self.providers,
            resources: &self.resources,
            data_sources: &self.data_sources,
            known_data_sources: &self.known_data_sources,
            data_source_results: &data_source_results,
            collect_only: self.collect_only.get(),
            provider_configs: &self.provider_configs,
            generated_files: &self.generated_files,
            diagnostics: Some(&collector),
        };
        let mut overrides = BTreeMap::new();
        for (file, source) in sources {
            match resolve_path(&root, file) {
                Ok(file) => {
                    overrides.insert(file, source.clone());
                }
                Err(error) => diagnostics.push(ValidationDiagnostic {
                    file: file.clone(),
                    range: SourceRange::default(),
                    severity: DiagnosticSeverity::Error,
                    message: error.to_string(),
                }),
            }
        }
        let mut active = Vec::new();
        let mut cache = HashMap::new();
        if let Err(error) = self.evaluate_module(
            &root,
            &entry,
            &context,
            &mut active,
            &mut cache,
            Some(&overrides),
        ) {
            diagnostics.push(diagnostic_from_error(&error, path.as_ref()));
        }
        diagnostics.extend(collector.into_inner());
        tracing::debug!(
            diagnostics = diagnostics.len(),
            resources = self.resources.borrow().len(),
            "Completed Starlark configuration analysis"
        );
        diagnostics
    }

    fn evaluate_module(
        &self,
        root: &Path,
        path: &Path,
        context: &ProviderContext<'_>,
        active: &mut Vec<PathBuf>,
        cache: &mut HashMap<PathBuf, FrozenModule>,
        overrides: Option<&BTreeMap<PathBuf, String>>,
    ) -> Result<FrozenModule> {
        if let Some(module) = cache.get(path) {
            tracing::trace!(module = %display_module_path(root, path), "Starlark module cache hit");
            return Ok(module.clone());
        }

        if let Some(cycle_start) = active.iter().position(|active_path| active_path == path) {
            let mut cycle = active[cycle_start..]
                .iter()
                .map(|path| display_module_path(root, path))
                .collect::<Vec<_>>();
            cycle.push(display_module_path(root, path));
            let cycle_display = cycle.join(" -> ");
            tracing::warn!(cycle = %cycle_display, "Detected cyclic Starlark module load");
            bail!("cyclic Starlark module load: {cycle_display}");
        }

        active.push(path.to_path_buf());
        let result = self.evaluate_module_inner(root, path, context, active, cache, overrides);
        active.pop();

        let module = result?;
        cache.insert(path.to_path_buf(), module.clone());
        Ok(module)
    }

    fn evaluate_module_inner(
        &self,
        root: &Path,
        path: &Path,
        context: &ProviderContext<'_>,
        active: &mut Vec<PathBuf>,
        cache: &mut HashMap<PathBuf, FrozenModule>,
        overrides: Option<&BTreeMap<PathBuf, String>>,
    ) -> Result<FrozenModule> {
        let source = match overrides.and_then(|overrides| overrides.get(path)) {
            Some(source) => source.clone(),
            None => fs::read_to_string(path)
                .with_context(|| format!("failed to read Starlark module `{}`", path.display()))?,
        };
        let display_path = display_module_path(root, path);
        tracing::trace!(module = %display_path, "Evaluating Starlark module");
        let ast = AstModule::parse(&display_path, source, &Dialect::Standard)
            .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))?;

        let mut modules = Vec::new();
        for load in ast.loads() {
            let loaded_path = resolve_path(root, Path::new(load.module_id)).map_err(|error| {
                if context.diagnostics.is_some() {
                    anyhow::Error::new(LocatedStarlarkError::at_span(&load.span, error.to_string()))
                } else {
                    error
                }
            })?;
            let loaded_module =
                self.evaluate_module(root, &loaded_path, context, active, cache, overrides)?;
            modules.push((load.module_id.to_owned(), loaded_module));
        }

        let modules = modules
            .iter()
            .map(|(name, module)| (name.as_str(), module))
            .collect();
        let loader = ReturnFileLoader { modules: &modules };

        Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
            let mut schema_types = BTreeMap::<String, Vec<String>>::new();
            for provider in context.providers.values() {
                for (ty, schema) in &provider.data_source_schemas {
                    schema_types
                        .entry(ty.clone())
                        .or_insert_with(|| schema.attributes.keys().cloned().collect());
                }
            }
            let declared = context.known_data_sources.borrow().clone();
            let results = context
                .data_source_results
                .iter()
                .map(|(key, value)| (key.clone(), value.to_string()))
                .collect();
            module.set(
                "data",
                module.heap().alloc(DataValue {
                    schema_types,
                    declared,
                    results,
                    collect_only: context.collect_only,
                    kind: DataValueKind::Root,
                }),
            );
            {
                let mut evaluator = Evaluator::new(&module);
                evaluator.set_loader(&loader);
                evaluator.extra = Some(context);
                evaluator.eval_module(ast, &self.globals)?;
            }

            Ok(module.freeze_named(FrozenHeapName::User(Box::new(display_path)))?)
        })
        .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))
        .context("failed to evaluate Starlark module")
    }
}

impl Default for StarlarkEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn is_relative_within_root(path: &Path) -> bool {
    !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn resolve_path(root: &Path, path: &Path) -> Result<PathBuf> {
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

fn display_module_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TestProject(PathBuf);

    impl TestProject {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("strata-config-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn provider_schema(resource_type: &str, attributes: serde_json::Value) -> ProviderSchema {
        serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                resource_type: {
                    "attributes": attributes
                }
            }
        }))
        .unwrap()
    }

    fn evaluate_resource(
        source: &str,
        providers: BTreeMap<String, ProviderSchema>,
    ) -> anyhow::Result<Vec<ResourceDefinition>> {
        let project = TestProject::new();
        project.write("main.strata", source);
        let engine = StarlarkEngine::with_root_and_providers(&project.0, providers);
        engine.parse()?;
        Ok(engine.resource_definitions())
    }

    #[test]
    fn data_source_results_are_available_to_resource_expressions_on_second_evaluation() {
        let project = TestProject::new();
        project.write(
            "main.strata",
            r#"
data_source("lookup", "demo", {})
data_source("lookup", "other", {})
resource("bucket", "demo", {"name": data["lookup"]["demo"]["id"], "other": data["lookup"]["other"].id})
"#,
        );
        let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
            "resource_schemas": {"bucket": {"attributes": {"name": {"type": "string", "required": true}, "other": {"type": "string", "required": true}}}},
            "data_source_schemas": {"lookup": {"attributes": {"id": {"type": "string", "computed": true}}}}
        })).unwrap();
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("test".to_owned(), provider)]),
        );
        engine.collect_data_sources().unwrap();
        assert_eq!(engine.data_source_definitions().len(), 2);
        engine.set_data_source_results(BTreeMap::from([
            (
                "lookup.demo".to_owned(),
                serde_json::json!({"id": "resolved"}),
            ),
            (
                "lookup.other".to_owned(),
                serde_json::json!({"id": "second"}),
            ),
        ]));
        engine.parse().unwrap();
        assert_eq!(
            engine.resource_definitions()[0].attributes["name"],
            "resolved"
        );
        assert_eq!(
            engine.resource_definitions()[0].attributes["other"],
            "second"
        );
    }

    #[test]
    fn global_data_mapping_supports_the_documented_ami_expression() {
        let project = TestProject::new();
        project.write(
            "main.strata",
            r#"
data_source("aws_ami", "ubuntu", {"most_recent": True})
ami_id = data["aws_ami"]["ubuntu"]["id"]
"#,
        );
        let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
            "data_source_schemas": {"aws_ami": {"attributes": {
                "most_recent": {"type": "boolean"},
                "id": {"type": "string", "computed": true}
            }}}
        }))
        .unwrap();
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("aws".to_owned(), provider)]),
        );
        engine.collect_data_sources().unwrap();
        engine.set_data_source_results(BTreeMap::from([(
            "aws_ami.ubuntu".to_owned(),
            serde_json::json!({"id": "ami-123"}),
        )]));
        let module = engine.parse().unwrap();
        assert_eq!(module.get("ami_id").unwrap().unpack_str(), Some("ami-123"));
    }

    #[test]
    fn data_namespace_reports_unknown_types_names_unresolved_sources_and_missing_attributes() {
        let project = TestProject::new();
        let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
            "data_source_schemas": {"lookup": {"attributes": {"id": {"type": "string", "computed": true}}}}
        })).unwrap();
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("test".to_owned(), provider)]),
        );
        for (source, expected) in [
            (
                "x = data[\"missing\"]",
                "Unknown data source type `missing`",
            ),
            (
                "x = data[\"lookup\"][\"missing\"]",
                "Unknown data source name `missing`",
            ),
            (
                "data_source(\"lookup\", \"known\", {})\nx = data[\"lookup\"][\"known\"]",
                "unresolved",
            ),
            (
                "data_source(\"lookup\", \"known\", {})\nx = data[\"lookup\"][\"known\"][\"missing\"]",
                "no attribute `missing`",
            ),
        ] {
            project.write("main.strata", source);
            if source.starts_with("data_source(") {
                if expected.contains("no attribute") {
                    project.write("main.strata", "data_source(\"lookup\", \"known\", {})\n");
                    engine.collect_data_sources().unwrap();
                    engine.set_data_source_results(BTreeMap::from([(
                        "lookup.known".to_owned(),
                        serde_json::json!({"id": "value"}),
                    )]));
                    project.write("main.strata", source);
                } else {
                    engine.collect_data_sources().unwrap();
                }
            }
            let error = engine.parse().unwrap_err();
            assert!(
                format!("{error:#}").contains(expected),
                "expected `{expected}` in {error:#}"
            );
        }
    }

    #[test]
    fn data_namespace_is_read_only() {
        let project = TestProject::new();
        project.write("main.strata", "data[\"lookup\"][\"known\"] = {}\n");
        let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
            "data_source_schemas": {"lookup": {"attributes": {}}}
        }))
        .unwrap();
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("test".to_owned(), provider)]),
        );
        let error = engine.parse().unwrap_err();
        assert!(format!("{error:#}").contains("read-only"));
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn loads_nested_modules_relative_to_project_root() {
        let project = TestProject::new();
        project.write(
            "main.strata",
            "load('pkg/main.star', 'message')\nresult = message + '!'\n",
        );
        project.write("pkg/main.star", "load('lib/values.star', 'message')\n");
        project.write("lib/values.star", "message = 'hello'\n");

        let module = StarlarkEngine::with_root(&project.0).parse().unwrap();
        assert_eq!(module.get("result").unwrap().unpack_str(), Some("hello!"));
    }

    #[test]
    fn analysis_reports_multiple_schema_errors_at_resource_locations() {
        let project = TestProject::new();
        let source = "resource(\"bucket\", \"demo\", {\"unknown\": True, \"count\": \"many\"})\nresource(\"missing\", \"other\", {})\n";
        project.write("main.strata", source);
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "name": {"type": "string", "required": true},
                "count": {"type": "number"}
            }),
        );
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("storage".to_owned(), schema)]),
        );

        let diagnostics = engine.analyze_file("main.strata", None);

        assert_eq!(diagnostics.len(), 4);
        assert!(
            diagnostics[0]
                .message
                .contains("Unknown resource configuration attribute")
        );
        assert!(diagnostics[1].message.contains("must be of type number"));
        assert!(
            diagnostics[2]
                .message
                .contains("Required resource configuration attribute")
        );
        assert!(
            diagnostics[3]
                .message
                .contains("No installed provider supports")
        );
        assert_eq!(diagnostics[0].file, PathBuf::from("main.strata"));
        assert_eq!(diagnostics[0].range.start.line, 0);
        assert!(diagnostics[0].range.end.column > diagnostics[0].range.start.column);
    }

    #[test]
    fn analysis_reports_syntax_errors_and_undefined_references() {
        let project = TestProject::new();
        project.write("main.strata", "value = missing_name\n");
        let engine = StarlarkEngine::with_root(&project.0);

        let undefined = engine.analyze_file("main.strata", None);
        assert_eq!(undefined.len(), 1);
        assert!(undefined[0].message.contains("missing_name"));
        assert_eq!(undefined[0].range.start.line, 0);

        let syntax = engine.analyze_file("main.strata", Some("value = ("));
        assert_eq!(syntax.len(), 1);
        assert_eq!(syntax[0].file, PathBuf::from("main.strata"));
        assert!(!syntax[0].message.is_empty());
    }

    #[test]
    fn analysis_detects_duplicate_addresses_and_missing_modules() {
        let project = TestProject::new();
        project.write(
            "main.strata",
            "resource(\"bucket\", \"same\", {})\nresource(\"bucket\", \"same\", {})\n",
        );
        let schema = provider_schema("bucket", serde_json::json!({}));
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("storage".to_owned(), schema)]),
        );

        let duplicate = engine.analyze_file("main.strata", None);
        assert_eq!(duplicate.len(), 1);
        assert!(duplicate[0].message.contains("Duplicate resource address"));

        let missing = engine.analyze_file("main.strata", Some("load('missing.star', 'value')\n"));
        assert_eq!(missing.len(), 1);
        assert!(missing[0].message.contains("missing.star"));
        assert_eq!(missing[0].file, PathBuf::from("main.strata"));
        assert_eq!(missing[0].range.start.line, 0);
        assert!(missing[0].range.end.column > missing[0].range.start.column);
    }

    #[test]
    fn analysis_uses_unsaved_source_overlays() {
        let project = TestProject::new();
        project.write("main.strata", "value = 1\n");
        let engine = StarlarkEngine::with_root(&project.0);

        let diagnostics = engine.analyze_file("main.strata", Some("value = ("));

        assert_eq!(diagnostics.len(), 1);
        assert!(!diagnostics[0].message.is_empty());
    }

    #[test]
    fn analysis_tracks_resources_and_overlays_in_loaded_modules() {
        let project = TestProject::new();
        project.write("main.strata", "load('resources.star', 'value')\n");
        project.write("resources.star", "value = 1\n");
        let schema = provider_schema("bucket", serde_json::json!({}));
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("storage".to_owned(), schema)]),
        );

        let diagnostics = engine.analyze_file_with_sources(
            "main.strata",
            &[(
                PathBuf::from("resources.star"),
                "resource(\"bucket\", \"demo\", {\"unsupported\": True})\nvalue = 1\n".to_owned(),
            )],
        );

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].file, PathBuf::from("resources.star"));
        assert!(diagnostics[0].message.contains("unsupported"));
    }

    #[test]
    fn reports_cyclic_module_loads() {
        let project = TestProject::new();
        project.write("main.strata", "load('other.star', 'value')\n");
        project.write("other.star", "load('main.strata', 'value')\n");

        let error = StarlarkEngine::with_root(&project.0)
            .parse()
            .unwrap_err()
            .to_string();
        assert!(error.contains("cyclic Starlark module load"));
    }

    #[test]
    fn rejects_module_paths_outside_project_root() {
        let project = TestProject::new();
        project.write("main.strata", "load('../outside.star', 'value')\n");

        let error = StarlarkEngine::with_root(&project.0)
            .parse()
            .unwrap_err()
            .to_string();
        assert!(error.contains("must stay within the project root"));
    }

    #[test]
    fn resolves_resource_type_and_registers_validated_definition() {
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "name": {"type": "string", "required": true},
                "enabled": {"type": "boolean"},
                "secret": {"type": "string", "sensitive": true}
            }),
        );
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let definitions = evaluate_resource(
            r#"resource("bucket", "demo", {
                "name": "demo-bucket",
                "enabled": True,
                "secret": "usable"
            })"#,
            providers,
        )
        .unwrap();

        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].address, ResourceId("bucket.demo".to_owned()));
        assert_eq!(
            definitions[0].resource_type,
            ResourceType("bucket".to_owned())
        );
        assert!(!definitions[0].create_before_destroy);
        assert_eq!(
            definitions[0].attributes,
            serde_json::json!({
                "name": "demo-bucket",
                "enabled": true,
                "secret": "usable"
            })
            .as_object()
            .unwrap()
            .clone()
        );
    }

    #[test]
    fn resource_create_before_destroy_is_optional_boolean() {
        let providers = BTreeMap::from([(
            "storage".to_owned(),
            provider_schema("bucket", serde_json::json!({"name": {"type": "string"}})),
        )]);
        let definitions = evaluate_resource(
            r#"resource("bucket", "demo", {"name": "demo"}, create_before_destroy = True)"#,
            providers.clone(),
        )
        .unwrap();
        assert!(definitions[0].create_before_destroy);

        let false_definitions = evaluate_resource(
            r#"resource("bucket", "demo", {"name": "demo"}, create_before_destroy = False)"#,
            providers.clone(),
        )
        .unwrap();
        assert!(!false_definitions[0].create_before_destroy);

        let error = evaluate_resource(
            r#"resource("bucket", "demo", {"name": "demo"}, create_before_destroy = "yes")"#,
            providers.clone(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("create_before_destroy"));

        let unsupported_kwarg = evaluate_resource(
            r#"resource("bucket", "demo", {"name": "demo"}, prevent_destroy = True)"#,
            providers.clone(),
        )
        .unwrap_err();
        assert!(format!("{unsupported_kwarg:#}").contains("prevent_destroy"));

        let project = TestProject::new();
        project.write(
            "main.strata",
            r#"resource("bucket", "demo", {"name": "demo"}, create_before_destroy = 1)"#,
        );
        let engine = StarlarkEngine::with_root_and_providers(&project.0, providers);
        let diagnostics = engine.analyze_file("main.strata", None);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("create_before_destroy"));
    }

    #[test]
    fn rejects_resource_types_without_a_provider() {
        let error =
            evaluate_resource(r#"resource("unknown", "demo", {})"#, BTreeMap::new()).unwrap_err();

        assert!(format!("{error:#}").contains("No installed provider supports resource type"));
    }

    #[test]
    fn rejects_ambiguous_resource_types() {
        let schema = provider_schema("bucket", serde_json::json!({}));
        let providers = BTreeMap::from([
            ("first".to_owned(), schema.clone()),
            ("second".to_owned(), schema),
        ]);

        let error = evaluate_resource(r#"resource("bucket", "demo", {})"#, providers).unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("ambiguous"));
        assert!(message.contains("first"));
        assert!(message.contains("second"));
    }

    #[test]
    fn rejects_missing_required_attributes() {
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "name": {"type": "string", "required": true}
            }),
        );
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let error = evaluate_resource(r#"resource("bucket", "demo", {})"#, providers).unwrap_err();

        assert!(
            format!("{error:#}")
                .contains("Required resource configuration attribute `name` is missing")
        );
    }

    #[test]
    fn rejects_values_with_invalid_attribute_types() {
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "name": {"type": "string"}
            }),
        );
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let error = evaluate_resource(r#"resource("bucket", "demo", {"name": 42})"#, providers)
            .unwrap_err();

        assert!(format!("{error:#}").contains("attribute `name` must be of type string"));
    }

    #[test]
    fn rejects_unknown_attributes() {
        let schema = provider_schema("bucket", serde_json::json!({}));
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let error = evaluate_resource(
            r#"resource("bucket", "demo", {"extra": "value"})"#,
            providers,
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("Unknown resource configuration attribute `extra`"));
    }

    #[test]
    fn rejects_computed_attributes_in_configuration() {
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "arn": {"type": "string", "computed": true}
            }),
        );
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let error = evaluate_resource(
            r#"resource("bucket", "demo", {"arn": "supplied"})"#,
            providers,
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("Computed attribute `arn` cannot be set"));
    }

    #[test]
    fn allows_optional_computed_attributes_in_configuration() {
        let schema = provider_schema(
            "local_file",
            serde_json::json!({
                "file_permission": {
                    "type": "string",
                    "computed": true,
                    "terraform_optional": true
                }
            }),
        );
        let providers = BTreeMap::from([("terraform:hashicorp/local@2.5.0".to_owned(), schema)]);

        let definitions = evaluate_resource(
            r#"resource("local_file", "test", {"file_permission": "0644"})"#,
            providers,
        )
        .unwrap();

        assert_eq!(definitions[0].attributes["file_permission"], "0644");
    }

    #[test]
    fn rejects_duplicate_resource_addresses() {
        let schema = provider_schema("bucket", serde_json::json!({}));
        let providers = BTreeMap::from([("storage".to_owned(), schema)]);

        let error = evaluate_resource(
            r#"
resource("bucket", "demo", {})
resource("bucket", "demo", {})
"#,
            providers,
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("Duplicate resource address `bucket.demo`"));
    }

    #[test]
    fn env_reads_values_from_process_environment() {
        let project = TestProject::new();
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        project.write(
            "main.strata",
            r#"configured_value = env("CARGO_MANIFEST_DIR")"#,
        );

        let module = StarlarkEngine::with_root(&project.0).parse().unwrap();

        assert!(
            module
                .get("configured_value")
                .unwrap()
                .unpack_str()
                .is_some_and(|value| value == expected)
        );
    }

    #[test]
    fn env_reports_missing_variables() {
        let project = TestProject::new();
        let name = format!("STRATA_MISSING_ENV_{}", std::process::id());
        assert!(std::env::var_os(&name).is_none());
        project.write(
            "main.strata",
            &format!(
                "configured_value = env({})",
                serde_json::to_string(&name).unwrap()
            ),
        );

        let error = StarlarkEngine::with_root(&project.0).parse().unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains(&name));
        assert!(message.contains("is not set"));
    }

    #[test]
    fn secret_values_remain_sensitive_through_copy_and_concatenation() {
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let schema = provider_schema(
            "bucket",
            serde_json::json!({
                "password": {"type": "string"},
                "copied": {"type": "string"},
                "combined": {"type": "string"},
                "ordinary": {"type": "string"},
                "schema_secret": {"type": "string", "sensitive": true},
                "nested": {}
            }),
        );
        let definitions = evaluate_resource(
            r#"
password = secret("CARGO_MANIFEST_DIR")
copied = password
combined = "prefix-" + password
resource("bucket", "demo", {
    "password": password,
    "copied": copied,
    "combined": combined,
    "ordinary": env("CARGO_MANIFEST_DIR"),
    "schema_secret": env("CARGO_MANIFEST_DIR"),
    "nested": {"items": [password]},
})
"#,
            BTreeMap::from([("storage".to_owned(), schema)]),
        )
        .unwrap();
        let definition = &definitions[0];

        assert!(definition.attributes["password"].as_str() == Some(expected.as_str()));
        assert!(definition.attributes["copied"].as_str() == Some(expected.as_str()));
        assert!(
            definition.attributes["combined"].as_str()
                == Some(format!("prefix-{expected}").as_str())
        );
        assert!(definition.attributes["ordinary"].as_str() == Some(expected.as_str()));
        assert!(definition.attributes["schema_secret"].as_str() == Some(expected.as_str()));
        assert!(definition.attributes["nested"]["items"][0].as_str() == Some(expected.as_str()));
        assert!(
            ["password", "copied", "combined", "nested", "schema_secret"]
                .iter()
                .all(|name| definition.sensitive_attributes.contains(*name))
        );
        assert!(!definition.sensitive_attributes.contains("ordinary"));
    }

    #[test]
    fn secret_reports_missing_variables_without_exposing_values() {
        let name = format!("STRATA_MISSING_SECRET_{}", std::process::id());
        assert!(std::env::var_os(&name).is_none());
        let project = TestProject::new();
        project.write(
            "main.strata",
            &format!(
                "configured_value = secret({})",
                serde_json::to_string(&name).unwrap()
            ),
        );

        let error = StarlarkEngine::with_root(&project.0).parse().unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains(&name));
        assert!(message.contains("is not set"));
    }

    #[test]
    fn secret_values_are_redacted_from_configuration_errors() {
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let schema = provider_schema("bucket", serde_json::json!({"value": {"type": "number"}}));
        let project = TestProject::new();
        project.write(
            "main.strata",
            r#"resource("bucket", "demo", {"value": secret("CARGO_MANIFEST_DIR")})"#,
        );
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("storage".to_owned(), schema)]),
        );

        let error = engine.parse().unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("must be of type number"));
        assert!(
            !message.contains(&expected),
            "configuration error exposed a sensitive value"
        );
    }

    #[test]
    fn env_rejects_empty_and_invalid_variable_names() {
        for name in ["", "9INVALID", "NOT=VALID", "HAS SPACE"] {
            let project = TestProject::new();
            project.write(
                "main.strata",
                &format!(
                    "configured_value = env({})",
                    serde_json::to_string(name).unwrap()
                ),
            );

            let error = StarlarkEngine::with_root(&project.0).parse().unwrap_err();
            assert!(format!("{error:#}").contains("Invalid environment variable name"));
        }
    }

    #[test]
    fn env_values_are_not_included_in_configuration_errors() {
        let project = TestProject::new();
        let expected_value = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let schema = provider_schema("bucket", serde_json::json!({"value": {"type": "number"}}));
        let engine = StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("storage".to_owned(), schema)]),
        );
        project.write(
            "main.strata",
            r#"resource("bucket", "demo", {"value": env("CARGO_MANIFEST_DIR")})"#,
        );

        let error = engine.parse().unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("must be of type number"));
        assert!(
            !message.contains(&expected_value),
            "configuration error exposed an environment value"
        );
    }
}
