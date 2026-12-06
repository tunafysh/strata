use anyhow::{Context, Result, anyhow, bail};
use starlark::{
    any::ProvidesStaticType,
    environment::{FrozenModule, Globals, GlobalsBuilder, Module},
    eval::{Evaluator, ReturnFileLoader},
    starlark_module,
    syntax::{AstModule, Dialect},
    values::{FrozenHeapName, dict::DictRef, none::NoneType},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    path::{Component, Path, PathBuf},
};
use strata_core::{
    resource::{ResourceAttributes, ResourceDefinition, ResourceId, ResourceType},
    schema::{AttributeType, ProviderSchema, ResourceSchema},
};

#[derive(ProvidesStaticType)]
struct ProviderContext<'a> {
    providers: &'a BTreeMap<String, ProviderSchema>,
    resources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
}

#[starlark_module]
fn strata_globals(builder: &mut GlobalsBuilder) {
    fn resource<'v>(
        #[starlark(require = pos)] ty: String,
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = eval
            .extra
            .ok_or_else(|| anyhow!("Evaluator context was not supplied."))?
            .downcast_ref::<ProviderContext>()
            .ok_or_else(|| anyhow!("Invalid evaluator context."))?;

        let matches: Vec<_> = context
            .providers
            .iter()
            .filter(|(_, provider)| provider.resource_schemas.contains_key(&ty))
            .collect();
        let provider = match matches.as_slice() {
            [] => bail!("No installed provider supports resource type `{ty}`."),
            [(_, provider)] => *provider,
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
        };
        let schema = &provider.resource_schemas[&ty];
        let attributes = validate_config(config, schema)?;
        let address = format!("{ty}.{name}");
        let definition = ResourceDefinition {
            address: ResourceId(address.clone()),
            resource_type: ResourceType(ty),
            attributes,
        };

        let mut resources = context
            .resources
            .try_borrow_mut()
            .map_err(|_| anyhow!("Resource registry is already mutably borrowed."))?;
        if resources.contains_key(&address) {
            bail!("Duplicate resource address `{address}`.");
        }
        resources.insert(address, definition);

        Ok(NoneType)
    }
}

fn validate_config(
    config: DictRef<'_>,
    schema: &ResourceSchema,
) -> anyhow::Result<ResourceAttributes> {
    let mut attributes = ResourceAttributes::new();

    for (key, value) in config.iter() {
        let key = key
            .unpack_str()
            .ok_or_else(|| anyhow!("Resource configuration attribute names must be strings."))?;
        let attribute_schema = schema
            .attributes
            .get(key)
            .ok_or_else(|| anyhow!("Unknown resource configuration attribute `{key}`."))?;
        if attribute_schema.computed {
            bail!("Computed attribute `{key}` cannot be set in resource configuration.");
        }

        let value = value.to_json_value().map_err(|_| {
            anyhow!("Resource configuration attribute `{key}` is not JSON-compatible.")
        })?;
        validate_attribute_type(&value, &attribute_schema.attribute_type, key)?;
        attributes.insert(key.to_owned(), value);
    }

    for (name, attribute_schema) in &schema.attributes {
        if attribute_schema.required && !attributes.contains_key(name) {
            bail!("Required resource configuration attribute `{name}` is missing.");
        }
    }

    Ok(attributes)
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

pub struct StarlarkEngine {
    globals: Globals,
    root: PathBuf,
    providers: BTreeMap<String, ProviderSchema>,
    resources: RefCell<BTreeMap<String, ResourceDefinition>>,
}

impl StarlarkEngine {
    pub fn new() -> Self {
        Self::with_root(".")
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self::with_root_and_providers(root, BTreeMap::new())
    }

    pub fn with_providers(providers: BTreeMap<String, ProviderSchema>) -> Self {
        Self::with_root_and_providers(".", providers)
    }

    pub fn with_root_and_providers(
        root: impl Into<PathBuf>,
        providers: BTreeMap<String, ProviderSchema>,
    ) -> Self {
        let globals = GlobalsBuilder::standard().with(strata_globals).build();
        Self {
            root: root.into(),
            globals,
            providers,
            resources: RefCell::new(BTreeMap::new()),
        }
    }

    pub fn resource_definitions(&self) -> Vec<ResourceDefinition> {
        self.resources.borrow().values().cloned().collect()
    }

    pub fn parse(&self) -> Result<FrozenModule> {
        self.parse_file("strata.star")
    }

    pub fn parse_file(&self, path: impl AsRef<Path>) -> Result<FrozenModule> {
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("failed to resolve project root `{}`", self.root.display()))?;
        let entry = resolve_path(&root, path.as_ref())?;
        let context = ProviderContext {
            providers: &self.providers,
            resources: &self.resources,
        };

        self.evaluate_module(
            &root,
            &entry,
            &context,
            &mut Vec::new(),
            &mut HashMap::new(),
        )
    }

    fn evaluate_module(
        &self,
        root: &Path,
        path: &Path,
        context: &ProviderContext<'_>,
        active: &mut Vec<PathBuf>,
        cache: &mut HashMap<PathBuf, FrozenModule>,
    ) -> Result<FrozenModule> {
        if let Some(module) = cache.get(path) {
            return Ok(module.clone());
        }

        if let Some(cycle_start) = active.iter().position(|active_path| active_path == path) {
            let mut cycle = active[cycle_start..]
                .iter()
                .map(|path| display_module_path(root, path))
                .collect::<Vec<_>>();
            cycle.push(display_module_path(root, path));
            bail!("cyclic Starlark module load: {}", cycle.join(" -> "));
        }

        active.push(path.to_path_buf());
        let result = self.evaluate_module_inner(root, path, context, active, cache);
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
    ) -> Result<FrozenModule> {
        let source = fs::read_to_string(path)
            .with_context(|| format!("failed to read Starlark module `{}`", path.display()))?;
        let display_path = display_module_path(root, path);
        let ast = AstModule::parse(&display_path, source, &Dialect::Standard)
            .map_err(|error| anyhow::anyhow!("{error}"))?;

        let mut modules = Vec::new();
        for load in ast.loads() {
            let loaded_path = resolve_path(root, Path::new(load.module_id))?;
            let loaded_module = self.evaluate_module(root, &loaded_path, context, active, cache)?;
            modules.push((load.module_id.to_owned(), loaded_module));
        }

        let modules = modules
            .iter()
            .map(|(name, module)| (name.as_str(), module))
            .collect();
        let mut loader = ReturnFileLoader { modules: &modules };

        Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
            {
                let mut evaluator = Evaluator::new(&module);
                evaluator.set_loader(&mut loader);
                evaluator.extra = Some(context);
                evaluator.eval_module(ast, &self.globals)?;
            }

            Ok(module.freeze_named(FrozenHeapName::User(Box::new(display_path)))?)
        })
        .map_err(|error| anyhow::anyhow!("{error}"))
        .context("failed to evaluate Starlark module")
    }
}

impl Default for StarlarkEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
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
        project.write("strata.star", source);
        let engine = StarlarkEngine::with_root_and_providers(&project.0, providers);
        engine.parse()?;
        Ok(engine.resource_definitions())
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
            "strata.star",
            "load('pkg/main.star', 'message')\nresult = message + '!'\n",
        );
        project.write("pkg/main.star", "load('lib/values.star', 'message')\n");
        project.write("lib/values.star", "message = 'hello'\n");

        let module = StarlarkEngine::with_root(&project.0).parse().unwrap();
        assert_eq!(module.get("result").unwrap().unpack_str(), Some("hello!"));
    }

    #[test]
    fn reports_cyclic_module_loads() {
        let project = TestProject::new();
        project.write("strata.star", "load('other.star', 'value')\n");
        project.write("other.star", "load('strata.star', 'value')\n");

        let error = StarlarkEngine::with_root(&project.0)
            .parse()
            .unwrap_err()
            .to_string();
        assert!(error.contains("cyclic Starlark module load"));
    }

    #[test]
    fn rejects_module_paths_outside_project_root() {
        let project = TestProject::new();
        project.write("strata.star", "load('../outside.star', 'value')\n");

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
        assert_eq!(
            definitions[0].attributes,
            serde_json::from_value(serde_json::json!({
                "name": "demo-bucket",
                "enabled": true,
                "secret": "usable"
            }))
            .unwrap()
        );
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
}
