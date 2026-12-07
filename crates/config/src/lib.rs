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
        FrozenHeapName, Heap, StarlarkValue, Value, ValueLike, dict::DictRef, none::NoneType,
        starlark_value,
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

#[derive(ProvidesStaticType)]
struct ProviderContext<'a> {
    providers: &'a BTreeMap<String, ProviderSchema>,
    resources: &'a RefCell<BTreeMap<String, ResourceDefinition>>,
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

#[starlark_value(type = "sensitive_string")]
impl<'v> StarlarkValue<'v> for SensitiveString {
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let rhs = if let Some(rhs) = rhs.unpack_str() {
            rhs.to_owned()
        } else if let Some(rhs) = rhs.downcast_ref::<Self>() {
            rhs.0.clone()
        } else {
            return None;
        };
        Some(Ok(heap.alloc(Self(format!("{}{rhs}", self.0)))))
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let lhs = lhs.unpack_str()?;
        Some(Ok(heap.alloc(Self(format!("{lhs}{}", self.0)))))
    }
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
        let (attributes, sensitive_attributes) = validate_config(config, schema, eval.heap())?;
        let address = format!("{ty}.{name}");
        let definition = ResourceDefinition {
            address: ResourceId(address.clone()),
            resource_type: ResourceType(ty),
            attributes,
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

        Ok(NoneType)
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
    let mut attributes = ResourceAttributes::new();
    let mut sensitive_attributes = BTreeSet::new();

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

        let sensitive = attribute_schema.sensitive || contains_sensitive_value(value, heap)?;
        let value = value.to_json_value().map_err(|_| {
            anyhow!("Resource configuration attribute `{key}` is not JSON-compatible.")
        })?;
        validate_attribute_type(&value, &attribute_schema.attribute_type, key)?;
        if sensitive {
            sensitive_attributes.insert(key.to_owned());
        }
        attributes.insert(key.to_owned(), value);
    }

    for (name, attribute_schema) in &schema.attributes {
        if attribute_schema.required && !attributes.contains_key(name) {
            bail!("Required resource configuration attribute `{name}` is missing.");
        }
    }

    Ok((attributes, sensitive_attributes))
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

#[derive(Debug)]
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
        self.parse_file("main.strata")
    }

    pub fn parse_file(&self, path: impl AsRef<Path>) -> Result<FrozenModule> {
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("failed to resolve project root `{}`", self.root.display()))?;
        let entry = resolve_path(&root, path.as_ref())?;
        self.resources.borrow_mut().clear();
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
        project.write("main.strata", source);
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
            "main.strata",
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
