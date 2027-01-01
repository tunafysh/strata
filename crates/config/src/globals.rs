use std::{fs, path::Path};

use anyhow::{Context as _, Result, anyhow, bail};
use starlark::{
    environment::GlobalsBuilder,
    eval::Evaluator,
    starlark_module, starlark_simple_value,
    values::{
        Heap, StarlarkValue, Value, ValueLike as _, dict::DictRef, none::NoneType, starlark_value,
    },
};
use strata_core::resource::{
    DataSourceDefinition, Definition, ResourceAttributes, ResourceDefinition, ResourceId,
    ResourceType,
};

use crate::{
    structs::DiagnosticSeverity,
    utils::{
        collect_config_errors, diagnostic_from_eval, find_provider_by_name,
        find_provider_for_data_source, find_provider_for_resource, is_relative_within_root,
        provider_context, read_environment, record_or_return_error, validate_config,
    },
};

use super::structs::SensitiveString;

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

starlark_simple_value!(SensitiveString);

pub(super) fn build_globals() -> starlark::environment::Globals {
    starlark::environment::GlobalsBuilder::standard()
        .with(strata_globals)
        .build()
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

        let result = (|| -> Result<()> {
            let provider = find_provider_for_data_source(context.providers, &ty)?;
            let schema = &provider.data_source_schemas[&ty];

            // Collection only needs the declaration and its dependencies.
            // Configuration values are validated during normal evaluation.
            let (attributes, sensitive_attributes, attribute_references) = if context.collect_only {
                (ResourceAttributes::new(), Default::default(), Vec::new())
            } else {
                validate_config(config, schema, eval.heap())?
            };

            let dependencies = super::utils::parse_dependencies(depends_on)?;
            let address = format!("{ty}.{name}");

            let definition = DataSourceDefinition {
                definition: Definition {
                    address: ResourceId(address.clone()),
                    resource_type: ResourceType(ty.clone()),
                    attributes,
                    attribute_references,
                    depends_on: dependencies,
                    sensitive_attributes,
                },
            };

            let mut sources = context
                .data_sources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Data source registry is already borrowed."))?;

            if sources.contains_key(&address) {
                bail!("Duplicate data source address `{address}`.");
            }

            sources.insert(address.clone(), definition);
            drop(sources);

            context
                .known_data_sources
                .borrow_mut()
                .insert(address.clone());

            context
                .declared_data_sources
                .write()
                .map_err(|_| anyhow!("Declared data source registry is poisoned."))?
                .insert(address.clone());

            tracing::debug!(address = %address, "Registered data source");

            Ok(())
        })();

        log_registration_error("data source", &ty, &name, &result);

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn provider<'v>(
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> Result<()> {
            let provider_name = find_provider_by_name(context.providers, &name)?;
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
            let attribute_count = config.as_object().map_or(0, |values| values.len());

            let mut configs = context
                .provider_configs
                .try_borrow_mut()
                .map_err(|_| anyhow!("Provider configuration registry is already borrowed."))?;

            if configs.contains_key(&provider_name) {
                bail!("Provider `{provider_name}` is already configured.");
            }

            configs.insert(provider_name.clone(), config);

            tracing::debug!(
                provider = %provider_name,
                attributes = attribute_count,
                "Registered provider configuration"
            );

            Ok(())
        })();

        log_registration_error("provider", &name, "", &result);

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

        let result = (|| -> Result<()> {
            let provider = find_provider_for_resource(context.providers, &ty)?;
            let schema = &provider.resource_schemas[&ty];

            // Resource collection is intentionally a no-op. It must not create
            // incomplete resource definitions with empty attributes.
            if context.collect_only {
                return Ok(());
            }

            let (attributes, sensitive_attributes, attribute_references) =
                if context.diagnostics.is_some() {
                    let (attributes, sensitive, references, errors) =
                        collect_config_errors(config, schema, eval.heap());

                    if !errors.is_empty() {
                        if let Some(diagnostics) = context.diagnostics {
                            diagnostics
                                .borrow_mut()
                                .extend(errors.into_iter().map(|message| {
                                    diagnostic_from_eval(eval, DiagnosticSeverity::Error, message)
                                }));
                        }

                        tracing::debug!(
                            resource_type = %ty,
                            name = %name,
                            "Skipped resource registration due to configuration errors"
                        );

                        return Ok(());
                    }

                    (attributes, sensitive, references)
                } else {
                    validate_config(config, schema, eval.heap())?
                };

            let depends_on = super::utils::parse_dependencies(depends_on)?;
            let dependency_count = depends_on.len();
            let address = format!("{ty}.{name}");

            let definition = ResourceDefinition {
                definition: Definition {
                    address: ResourceId(address.clone()),
                    resource_type: ResourceType(ty.clone()),
                    attributes,
                    attribute_references,
                    sensitive_attributes,
                    depends_on,
                },
                recreate,
                create_before_destroy,
            };

            let mut resources = context
                .resources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Resource registry is already borrowed."))?;

            if resources.contains_key(&address) {
                bail!("Duplicate resource address `{address}`.");
            }

            resources.insert(address.clone(), definition);
            drop(resources);

            context
                .declared_resources
                .write()
                .map_err(|_| anyhow!("Declared resource registry is poisoned."))?
                .insert(address.clone());

            tracing::debug!(
                address = %address,
                create_before_destroy,
                recreate,
                dependencies = dependency_count,
                "Registered resource"
            );

            Ok(())
        })();

        log_registration_error("resource", &ty, &name, &result);

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn file<'v>(
        #[starlark(require = pos)] path: String,
        #[starlark(require = pos)] content: String,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> Result<()> {
            let relative = Path::new(&path);

            if path.is_empty() || !is_relative_within_root(relative) {
                bail!("Generated file path `{path}` must stay within the project root.");
            }

            let destination = context.root.join(relative);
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

            let content_bytes = content.len();
            files.insert(relative.to_path_buf(), content);

            tracing::debug!(
                path = %path,
                content_bytes,
                "Registered generated file"
            );

            Ok(())
        })();

        log_registration_error("generated file", &path, "", &result);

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

            if values.contains_key(key) {
                bail!("Duplicate template variable `{key}`.");
            }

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

fn log_registration_error(kind: &str, ty: &str, name: &str, result: &Result<()>) {
    if let Err(error) = result {
        tracing::warn!(
            declaration = kind,
            declaration_type = ty,
            name,
            error = %error,
            "Failed to register Starlark declaration"
        );
    }
}
