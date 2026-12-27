use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use allocative::Allocative;
use anyhow::anyhow;
use serde::Serialize;
use starlark::{
    any::ProvidesStaticType,
    starlark_simple_value,
    values::{Heap, StarlarkValue, Value, starlark_value},
};
use strata_core::{resource::ResourceDefinition, schema::ProviderSchema};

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
pub(crate) struct ProviderContext<'a> {
    pub(crate) root: &'a Path,
    pub(crate) providers: &'a BTreeMap<String, ProviderSchema>,
    pub(crate) resources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
    pub(crate) data_sources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
    pub(crate) known_data_sources: &'a RefCell<BTreeSet<String>>,
    pub(crate) data_source_results: &'a BTreeMap<String, serde_json::Value>,
    pub(crate) resource_results: &'a BTreeMap<String, serde_json::Value>,
    pub(crate) collect_only: bool,
    pub(crate) provider_configs: &'a RefCell<BTreeMap<String, serde_json::Value>>,
    pub(crate) generated_files: &'a RefCell<BTreeMap<PathBuf, String>>,
    pub(crate) diagnostics: Option<&'a RefCell<Vec<ValidationDiagnostic>>>,
    pub(crate) declared_resources: Arc<RwLock<BTreeSet<String>>>,
    pub(crate) declared_data_sources: Arc<RwLock<BTreeSet<String>>>,
}

#[derive(Allocative, ProvidesStaticType, Serialize)]
#[serde(transparent)]
pub struct SensitiveString(pub(crate) String);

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

#[derive(Allocative, Serialize)]
pub struct DataValueState {
    pub schema_types: BTreeMap<String, Vec<String>>,
    pub declared_data_sources: Arc<RwLock<BTreeSet<String>>>,
    pub declared_resources: Arc<RwLock<BTreeSet<String>>>,
    pub data_source_results: BTreeMap<String, String>,
    pub resource_results: BTreeMap<String, String>,
    pub collect_only: bool,
}

#[derive(Allocative, ProvidesStaticType, Serialize)]
pub struct DataValue {
    pub(crate) state: Arc<DataValueState>,
    pub(crate) kind: DataValueKind,
}

#[derive(Allocative, Debug, ProvidesStaticType, Serialize)]
pub enum DataValueKind {
    Root,
    Type(String),
    Attributes {
        path: String,
        json: String,
    },

    Resource {
        address: String,
        attribute_path: Vec<String>,
    },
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
                if !self.state.schema_types.contains_key(key) {
                    return Err(starlark::Error::new_other(anyhow!(
                        "Unknown data source type `{key}`."
                    )));
                }

                Ok(heap.alloc(DataValue {
                    state: Arc::clone(&self.state),
                    kind: DataValueKind::Type(key.to_owned()),
                }))
            }
            DataValueKind::Type(ty) => {
                let address = format!("{ty}.{key}");
                let state = &self.state;
                let declared_resources = self.state.declared_resources.read().map_err(|e| {
                    starlark::Error::new_other(anyhow!("Failed to read declared resources: {e}"))
                })?;

                let is_declared = declared_resources.contains(&address);
                let declared_data_sources =
                    self.state.declared_data_sources.read().map_err(|e| {
                        starlark::Error::new_other(anyhow!(
                            "Failed to read declared data sources: {e}"
                        ))
                    })?;
                eprintln!(
                    "DEBUG: address={address}, collect_only={}, declared={}",
                    state.collect_only, is_declared
                );
                let results = if is_declared {
                    &state.resource_results
                } else {
                    &state.data_source_results
                };

                let Some(json) = results.get(&address) else {
                    if is_declared {
                        return Ok(heap.alloc(DataValue {
                            state: Arc::clone(&self.state),
                            kind: DataValueKind::Resource {
                                address,
                                attribute_path: Vec::new(),
                            },
                        }));
                    }
                    let message = if is_declared {
                        format!("Resource `{address}` is unresolved.")
                    } else if declared_data_sources.contains(&address) {
                        format!("Data source `{address}` is unresolved.")
                    } else {
                        format!("Unknown instance name `{key}` for type `{ty}`.")
                    };
                    return Err(starlark::Error::new_other(anyhow!(message)));
                };
                Ok(heap.alloc(DataValue {
                    state: Arc::clone(&self.state),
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
                        state: Arc::clone(&self.state),
                        kind: DataValueKind::Attributes {
                            path: format!("{path}.{key}"),
                            json: value.to_string(),
                        },
                    }));
                }
                Ok(heap.alloc(value.clone()))
            }
            DataValueKind::Resource {
                address,
                attribute_path,
            } => {
                let mut attribute_path = attribute_path.clone();
                attribute_path.push(key.to_owned());

                Ok(heap.alloc(DataValue {
                    state: Arc::clone(&self.state),
                    kind: DataValueKind::Resource {
                        address: address.clone(),
                        attribute_path,
                    },
                }))
            }
        }
    }

    fn set_at(&self, _index: Value<'v>, _new_value: Value<'v>) -> starlark::Result<()> {
        Err(starlark::Error::new_other(anyhow!(
            "Resolved data source results are read-only."
        )))
    }
}

#[derive(Debug)]
pub struct LocatedStarlarkError {
    pub(crate) file: PathBuf,
    pub(crate) range: SourceRange,
    pub(crate) message: String,
}

impl LocatedStarlarkError {
    pub fn new(error: starlark::Error) -> Self {
        error.span().map_or_else(
            || Self {
                file: PathBuf::from("main.strata"),
                range: SourceRange::default(),
                message: error.to_string(),
            },
            |span| Self::at_span(span, error.to_string()),
        )
    }

    pub fn at_span(span: &starlark::codemap::FileSpan, message: String) -> Self {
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
