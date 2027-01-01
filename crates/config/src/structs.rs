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
    values::{Heap, StarlarkValue, Value, none::NoneType, starlark_value},
};
use strata_core::{
    resource::{DataSourceDefinition, ResourceDefinition},
    schema::ProviderSchema,
};
use tracing::debug;

// -----------------------------------------------------------------------------
// Diagnostics
// -----------------------------------------------------------------------------

/// Severity attached to a [`ValidationDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
}

/// Zero-based source position within a Starlark file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourcePosition {
    pub line: usize,
    pub column: usize,
}

/// Half-open source span within a Starlark file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourceRange {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

/// A diagnostic produced while parsing, loading, or validating configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationDiagnostic {
    pub file: PathBuf,
    pub range: SourceRange,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

// -----------------------------------------------------------------------------
// Evaluation context
// -----------------------------------------------------------------------------

/// Shared context exposed to Starlark functions during configuration evaluation.
///
/// The referenced collections are owned by the engine. Interior mutability is
/// used only for state that Starlark functions need to update while evaluating.
#[derive(ProvidesStaticType)]
pub(crate) struct ProviderContext<'a> {
    pub(crate) root: &'a Path,
    pub(crate) providers: &'a BTreeMap<String, ProviderSchema>,
    pub(crate) resources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
    pub(crate) data_sources: &'a RefCell<BTreeMap<String, DataSourceDefinition>>,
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

// -----------------------------------------------------------------------------
// Sensitive values
// -----------------------------------------------------------------------------

/// A string whose contents must not appear in ordinary debug or display output.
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

// -----------------------------------------------------------------------------
// Provider type namespace
// -----------------------------------------------------------------------------

/// Shared state backing every `DataValue` created during Starlark evaluation.
///
/// Cloning a `DataValue` only clones the `Arc`, so type namespaces share
/// declarations and provider results during evaluation.
#[derive(Allocative, Serialize)]
pub struct DataValueState {
    /// Provider types exposed as top-level Starlark namespaces.
    pub schema_types: BTreeMap<String, Vec<String>>,

    /// Addresses declared as data sources during evaluation.
    pub declared_data_sources: Arc<RwLock<BTreeSet<String>>>,

    /// Addresses declared as resources during evaluation.
    pub declared_resources: Arc<RwLock<BTreeSet<String>>>,

    /// Resolved data-source results, indexed by their full address.
    pub data_source_results: BTreeMap<String, String>,

    /// Resolved resource results, indexed by their full address.
    pub resource_results: BTreeMap<String, String>,

    /// Whether evaluation is collecting declarations rather than consuming
    /// resolved provider results.
    pub collect_only: bool,
}

/// A Starlark value representing a provider type, resolved result, or
/// deferred resource reference.
///
/// `DataValue` is intentionally a small wrapper around shared evaluation state.
/// Its [`DataValueKind`] determines what an individual instance represents.
#[derive(Allocative, ProvidesStaticType, Serialize)]
pub struct DataValue {
    pub(crate) state: Arc<DataValueState>,
    pub(crate) kind: DataValueKind,
}

/// The current state of a [`DataValue`].
///
/// The `Type` variant navigates provider instances. `Attributes` represents
/// resolved JSON, while `Resource` preserves a reference that cannot be
/// resolved until its producing resource has been evaluated.
#[derive(Allocative, Debug, ProvidesStaticType, Serialize)]
pub enum DataValueKind {
    /// A provider type, such as `local_file`.
    Type(String),

    /// An already-resolved provider result.
    Attributes {
        /// Full address of the provider instance.
        path: String,

        /// Resolved provider attributes.
        value: serde_json::Value,
    },

    /// A deferred reference to a resource attribute.
    ///
    /// The reference is extracted during configuration validation and later
    /// used to construct the dependency graph.
    Resource {
        /// Address of the referenced resource.
        address: String,

        /// Attribute path relative to that resource.
        attribute_path: Vec<String>,
    },
}

impl DataValue {
    /// Creates another view into the same evaluation state.
    fn new(state: &Arc<DataValueState>, kind: DataValueKind) -> Self {
        Self {
            state: Arc::clone(state),
            kind,
        }
    }

    /// Wraps an internal error for propagation through Starlark.
    fn error(error: impl Into<anyhow::Error>) -> starlark::Error {
        starlark::Error::new_other(error.into())
    }

    /// Resolves an instance under a provider type.
    ///
    /// If a resource has been declared but has no result yet, preserve it as a
    /// deferred reference instead of failing during Starlark evaluation.
    fn at_type<'v>(&self, ty: &str, key: &str, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let address = format!("{ty}.{key}");

        let is_resource = self
            .state
            .declared_resources
            .read()
            .map_err(|error| Self::error(anyhow!("Failed to read declared resources: {error}")))?
            .contains(&address);

        let is_declared_data_source = self
            .state
            .declared_data_sources
            .read()
            .map_err(|error| Self::error(anyhow!("Failed to read declared data sources: {error}")))?
            .contains(&address);

        debug!(
            "address={address}, collect_only={}, declared={is_resource}",
            self.state.collect_only
        );

        let results = if is_resource {
            &self.state.resource_results
        } else {
            &self.state.data_source_results
        };

        let Some(json) = results.get(&address) else {
            if is_resource {
                return Ok(heap.alloc(Self::new(
                    &self.state,
                    DataValueKind::Resource {
                        address,
                        attribute_path: Vec::new(),
                    },
                )));
            }

            if self.state.collect_only {
                return Ok(heap.alloc(Self::new(
                    &self.state,
                    DataValueKind::Attributes {
                        path: address,
                        value: serde_json::Value::Object(Default::default()),
                    },
                )));
            }

            let message = if is_declared_data_source {
                format!("Data source `{address}` is unresolved.")
            } else {
                format!("Unknown instance name `{key}` for type `{ty}`.")
            };

            return Err(Self::error(anyhow!(message)));
        };

        let value = serde_json::from_str(json).map_err(|error| {
            Self::error(anyhow!("Failed to parse result for `{address}`: {error}"))
        })?;

        Ok(heap.alloc(Self::new(
            &self.state,
            DataValueKind::Attributes {
                path: address,
                value,
            },
        )))
    }

    /// Reads an attribute from an already-resolved provider result.
    ///
    /// Nested objects remain `DataValue`s so further attribute access can
    /// continue through the same implementation.
    fn at_attributes<'v>(
        &self,
        path: &str,
        value: &serde_json::Value,
        key: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let object = value
            .as_object()
            .ok_or_else(|| Self::error(anyhow!("Provider result `{path}` is not an object.")))?;

        let Some(value) = object.get(key) else {
            if self.state.collect_only {
                return Ok(heap.alloc(NoneType));
            }
            return Err(Self::error(anyhow!(
                "Provider result `{path}` has no attribute `{key}`."
            )));
        };

        if value.is_object() {
            return Ok(heap.alloc(Self::new(
                &self.state,
                DataValueKind::Attributes {
                    path: format!("{path}.{key}"),
                    value: value.clone(),
                },
            )));
        }

        Ok(heap.alloc(value.clone()))
    }

    /// Extends a deferred resource reference by one attribute.
    ///
    /// No provider lookup happens here. The resulting path is resolved later
    /// by the engine's dependency and attribute-reference handling.
    fn at_resource<'v>(
        &self,
        address: &str,
        attribute_path: &[String],
        key: &str,
        heap: Heap<'v>,
    ) -> starlark::Result<Value<'v>> {
        let mut path = attribute_path.to_vec();
        path.push(key.to_owned());

        Ok(heap.alloc(Self::new(
            &self.state,
            DataValueKind::Resource {
                address: address.to_owned(),
                attribute_path: path,
            },
        )))
    }
}

// -----------------------------------------------------------------------------
// Starlark integration
// -----------------------------------------------------------------------------

impl fmt::Display for DataValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("provider reference")
    }
}

impl fmt::Debug for DataValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DataValue((provider result))")
    }
}

starlark_simple_value!(DataValue);

/// Exposes provider results and deferred references to Starlark attribute access.
#[starlark_value(type = "provider_reference")]
impl<'v> StarlarkValue<'v> for DataValue {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        self.at(heap.alloc(attribute), heap).ok()
    }

    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let key = index
            .unpack_str()
            .ok_or_else(|| Self::error(anyhow!("Provider type keys must be strings.")))?;

        match &self.kind {
            DataValueKind::Type(ty) => self.at_type(ty, key, heap),
            DataValueKind::Attributes { path, value } => self.at_attributes(path, value, key, heap),
            DataValueKind::Resource {
                address,
                attribute_path,
            } => self.at_resource(address, attribute_path, key, heap),
        }
    }

    fn set_at(&self, _index: Value<'v>, _new_value: Value<'v>) -> starlark::Result<()> {
        Err(Self::error(anyhow!(
            "Resolved data source results are read-only."
        )))
    }
}

// -----------------------------------------------------------------------------
// Source-aware errors
// -----------------------------------------------------------------------------

/// An error carrying the source location of the Starlark expression that
/// produced it.
///
/// Keeping the original location allows diagnostics to remain useful after
/// errors pass through the engine's internal error-handling layers.
#[derive(Debug)]
pub struct LocatedStarlarkError {
    pub(crate) file: PathBuf,
    pub(crate) range: SourceRange,
    pub(crate) message: String,
}

impl LocatedStarlarkError {
    /// Captures the source location from a Starlark error when available.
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

    /// Creates a located error from an explicit Starlark source span.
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
