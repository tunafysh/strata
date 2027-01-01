use crate::providers::{
    InstalledProvider, detect_providers, preferred_provider_name,
    provider_schemas_for_configuration,
};

use super::*;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use strata_core::resource::{DataSourceDefinition, ResourceId, ResourceType};

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);
type ProviderCalls = Arc<Mutex<Vec<(ResourceOperation, String)>>>;

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

struct TestProject(PathBuf);

impl TestProject {
    fn new() -> Self {
        let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("strata-engine-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Clone)]
struct MockProvider {
    calls: Arc<Mutex<Vec<(ResourceOperation, String)>>>,
    fail_on: Option<String>,
    fail_operation: Option<ResourceOperation>,
    fail_create_value: Option<String>,
}

impl ProviderOperations for MockProvider {
    fn read_data_source<'a>(
        &'a mut self,
        definition: DataSourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((ResourceOperation::Read, definition.address.0.clone()));
            Ok(ResourceState {
                address: definition.address.clone(),
                resource_type: definition.resource_type.clone(),
                attributes: serde_json::json!({"id": "from-data-source"})
                    .as_object()
                    .unwrap()
                    .clone(),
                create_before_destroy: false,
                provider: None,
                depends_on: Vec::new(),
                sensitive_attributes: Default::default(),
                provider_metadata: Default::default(),
            })
        })
    }
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>> {
        Box::pin(async move {
            let address = match &input {
                OperationInput::Create { definition } => definition.address.0.clone(),
                OperationInput::Update { desired, .. } => desired.address.0.clone(),
                OperationInput::Delete { state } => state.address.0.clone(),
                OperationInput::Read { address } => address.0.clone(),
            };
            self.calls
                .lock()
                .unwrap()
                .push((operation, address.clone()));
            let selected_failure = self.fail_on.as_deref() == Some(address.as_str())
                && self
                    .fail_operation
                    .is_none_or(|failed_operation| failed_operation == operation);
            let create_value_failure = matches!(
                &input,
                OperationInput::Create { definition }
                    if self.fail_create_value.as_ref().is_some_and(|value| {
                        definition.attributes.get("value") == Some(&serde_json::json!(value))
                    })
            );
            if selected_failure || create_value_failure {
                let sensitive_value = match &input {
                    OperationInput::Create { definition } => definition
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| definition.attributes.get(name)),
                    OperationInput::Update { desired, .. } => desired
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| desired.attributes.get(name)),
                    OperationInput::Delete { state } => state
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| state.attributes.get(name)),
                    OperationInput::Read { .. } => None,
                };
                if let Some(value) = sensitive_value {
                    bail!("mock provider failure: {value}");
                }
                bail!("mock provider failure");
            }

            match (operation, input) {
                (ResourceOperation::Create, OperationInput::Create { definition }) => {
                    let mut attributes = definition.attributes.clone();
                    attributes.insert("provider_result".to_owned(), serde_json::json!("created"));
                    Ok(OperationOutput::Create(ResourceState {
                        address: definition.address.clone(),
                        resource_type: definition.resource_type.clone(),
                        attributes,
                        create_before_destroy: false,
                        provider: None,
                        depends_on: Vec::new(),
                        sensitive_attributes: definition.sensitive_attributes.clone(),
                        provider_metadata: Default::default(),
                    }))
                }
                (ResourceOperation::Update, OperationInput::Update { desired, .. }) => {
                    let mut attributes = desired.attributes.clone();
                    attributes.insert("provider_result".to_owned(), serde_json::json!("updated"));
                    Ok(OperationOutput::Update(ResourceState {
                        address: desired.address.clone(),
                        resource_type: desired.resource_type.clone(),
                        attributes,
                        create_before_destroy: false,
                        provider: None,
                        depends_on: Vec::new(),
                        sensitive_attributes: desired.sensitive_attributes.clone(),
                        provider_metadata: Default::default(),
                    }))
                }
                (ResourceOperation::Delete, OperationInput::Delete { .. }) => {
                    Ok(OperationOutput::Delete)
                }
                _ => bail!("unexpected mock operation input"),
            }
        })
    }

    fn configure<'a>(
        &'a mut self,
        _config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn requires_replacement<'a>(
        &'a mut self,
        _current: ResourceState,
        _desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move { Ok(self.fail_create_value.is_some()) })
    }
}

fn apply_test_engine(
    project: &TestProject,
    configuration: &str,
    resources: Vec<ResourceState>,
    fail_on: Option<&str>,
) -> (Engine, ProviderCalls) {
    apply_test_engine_with_failure(project, configuration, resources, fail_on, None, None)
}

fn apply_test_engine_with_failure(
    project: &TestProject,
    configuration: &str,
    resources: Vec<ResourceState>,
    fail_on: Option<&str>,
    fail_operation: Option<ResourceOperation>,
    fail_create_value: Option<&str>,
) -> (Engine, ProviderCalls) {
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(project.0.join("main.strata"), configuration).unwrap();
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::to_string(&StateFile {
            version: 1,
            resources,
        })
        .unwrap(),
    )
    .unwrap();

    let schema: ProviderSchema = serde_json::from_value(serde_json::json!({
        "resource_schemas": {
            "thing": {
                "attributes": {
                    "value": {"type": "string", "required": true}
                }
            }
        },
        "data_source_schemas": {
            "lookup": {"attributes": {"id": {"type": "string", "computed": true}}}
        }
    }))
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = InstalledProvider {
        address: None,
        schema: schema.clone(),
        instance: Some(Box::new(MockProvider {
            calls: calls.clone(),
            fail_on: fail_on.map(str::to_owned),
            fail_operation,
            fail_create_value: fail_create_value.map(str::to_owned),
        })),
    };
    let engine = Engine {
        config_engine: StarlarkEngine::with_root_and_providers(
            &project.0,
            BTreeMap::from([("test".to_owned(), schema)]),
        ),
        project_root: fs::canonicalize(&project.0).unwrap(),
        providers: Some(BTreeMap::from([("test".to_owned(), provider)])),
        _provider_runtime: None,
        discover_providers: false,
    };

    (engine, calls)
}

#[tokio::test]
async fn data_sources_resolve_before_resources_and_never_enter_state() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"data_source("lookup", "chosen", {})
resource("thing", "created", {"value": lookup.chosen.id})"#,
        Vec::new(),
        None,
    );
    engine.apply().await.unwrap();
    let calls = calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            (ResourceOperation::Read, "lookup.chosen".to_owned()),
            (ResourceOperation::Create, "thing.created".to_owned()),
        ]
    );
    let state = engine.load_state().unwrap();
    assert_eq!(state.len(), 1);
    assert_eq!(state[0].address.0, "thing.created");
    assert_eq!(state[0].attributes["value"], "from-data-source");
}

fn resource_state(address: &str, value: &str) -> ResourceState {
    ResourceState {
        address: ResourceId(address.to_owned()),
        resource_type: ResourceType("thing".to_owned()),
        attributes: serde_json::from_value(serde_json::json!({"value": value})).unwrap(),
        create_before_destroy: false,
        provider: Some("test".to_string()),
        depends_on: Vec::new(),
        sensitive_attributes: Default::default(),
        provider_metadata: Default::default(),
    }
}

fn resource_state_with_result(address: &str, value: &str, result: &str) -> ResourceState {
    let mut state = resource_state(address, value);
    state
        .attributes
        .insert("provider_result".to_owned(), serde_json::json!(result));
    state.provider = Some("test".to_owned());
    state
}

fn persisted_resources(project: &TestProject) -> Vec<ResourceState> {
    let state: StateFile =
        serde_json::from_slice(&fs::read(project.0.join(".strata/state.json")).unwrap()).unwrap();
    state.resources
}

#[test]
fn state_pull_preserves_versioned_json_and_state_remove_never_calls_provider() {
    let project = TestProject::new();
    let resource = resource_state("thing.example", "value");
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::to_vec(&StateFile {
            version: 1,
            resources: vec![resource.clone()],
        })
        .unwrap(),
    )
    .unwrap();
    let engine = Engine::from_project_root(&project.0).unwrap();

    let pulled: serde_json::Value = serde_json::from_str(&engine.state_pull().unwrap()).unwrap();
    assert_eq!(pulled["version"], 1);
    assert_eq!(pulled["resources"][0]["address"], "thing.example");
    engine.state_remove("thing.example").unwrap();
    assert!(persisted_resources(&project).is_empty());
    assert!(engine.state_remove("thing.example").is_err());
}

#[test]
fn parse_configuration_returns_resource_definitions() {
    let project = TestProject::new();
    fs::write(
        project.0.join("main.strata"),
        r#"resource("bucket", "demo", {"name": "demo-bucket"})"#,
    )
    .unwrap();
    let providers = BTreeMap::from([(
        "storage".to_owned(),
        serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                "bucket": {
                    "attributes": {
                        "name": {"type": "string", "required": true}
                    }
                }
            }
        }))
        .unwrap(),
    )]);
    let mut engine = Engine {
        config_engine: StarlarkEngine::with_root_and_providers(&project.0, providers),
        project_root: project.0.clone(),
        providers: None,
        _provider_runtime: None,
        discover_providers: false,
    };

    let desired_state = block_on(engine.parse_configuration()).unwrap();

    assert_eq!(desired_state.len(), 1);
    assert_eq!(
        desired_state[0].address,
        ResourceId("bucket.demo".to_owned())
    );
    assert_eq!(
        desired_state[0].resource_type,
        ResourceType("bucket".to_owned())
    );
    assert_eq!(
        desired_state[0].attributes["name"],
        serde_json::json!("demo-bucket")
    );
}

#[test]
fn provider_discovery_returns_empty_when_no_providers_are_installed() {
    let project = TestProject::new();

    assert!(block_on(detect_providers(&project.0)).unwrap().1.is_empty());
}

#[test]
fn terraform_provider_wins_when_resource_schemas_overlap() {
    let schemas = BTreeMap::from([
        (
            "file".to_owned(),
            serde_json::from_value(serde_json::json!({
                "resource_schemas": {
                    "local_file": {
                        "attributes": {
                            "filename": {"type": "string", "required": true}
                        }
                    }
                }
            }))
            .unwrap(),
        ),
        (
            "terraform:hashicorp/local@2.9.1".to_owned(),
            serde_json::from_value(serde_json::json!({
                "resource_schemas": {
                    "local_file": {
                        "attributes": {
                            "filename": {"type": "string", "required": true},
                            "content": {"type": "string", "required": true}
                        }
                    }
                }
            }))
            .unwrap(),
        ),
    ]);

    let schemas = provider_schemas_for_configuration(schemas);

    assert!(!schemas["file"].resource_schemas.contains_key("local_file"));
    assert!(
        schemas["terraform:hashicorp/local@2.9.1"]
            .resource_schemas
            .contains_key("local_file")
    );
    assert_eq!(
        preferred_provider_name(&[
            "file".to_owned(),
            "terraform:hashicorp/local@2.9.1".to_owned()
        ]),
        Some("terraform:hashicorp/local@2.9.1")
    );
}

#[test]
#[cfg(unix)]
fn providers_lists_terraform_metadata_without_launching_provider() {
    let project = TestProject::new();
    let executable = project.0.join(
            ".terraform/providers/registry.terraform.io/corentinptrl/ios/1.0.0/linux_amd64/terraform-provider-ios_v1",
        );
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(
        &executable,
        "#!/bin/sh\necho 'This binary is a plugin. These are not meant to be executed directly.'\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

    let engine = Engine::from_project_root(&project.0).unwrap();
    let providers = engine.providers().unwrap();

    assert_eq!(providers.len(), 1);
    assert_eq!(
        providers[0].address,
        "registry.terraform.io/corentinptrl/ios".parse().unwrap()
    );
    assert_eq!(providers[0].version, "1.0.0");
    assert!(engine.providers.is_none());
}

#[test]
fn engine_creation_defers_provider_instantiation_until_configuration_is_parsed() {
    let project = TestProject::new();
    let provider_dir = project.0.join(".strata/providers/unused");
    fs::create_dir_all(&provider_dir).unwrap();
    fs::write(
        provider_dir.join("manifest.toml"),
        r#"
version = "0.1.0"
api_version = "0.1.0"

[address]
name = "unused"
author = "test"
registry = "example"

[capabilities]
filesystem = false
network = false
environment = false
process = false
"#,
    )
    .unwrap();
    fs::write(provider_dir.join("provider.wasm"), "not wasm").unwrap();
    fs::write(project.0.join("main.strata"), "").unwrap();

    let mut engine = Engine::from_project_root(&project.0).unwrap();

    assert!(engine.providers.is_none());
    assert!(!provider_dir.join("data").exists());
    let error = block_on(engine.parse_configuration()).unwrap_err();
    assert!(
        format!("{error:#}").contains("failed to compile provider WASM"),
        "{error:#}"
    );
    assert!(provider_dir.join("data").exists());
}

#[test]
fn provider_removal_uses_manifest_identity_and_preserves_other_installations() {
    let project = TestProject::new();
    for (directory, name) in [("hashicorp/local", "local"), ("example/other", "other")] {
        let provider_dir = project.0.join(".strata/providers").join(directory);
        fs::create_dir_all(&provider_dir).unwrap();
        fs::write(provider_dir.join("provider.wasm"), "component").unwrap();
        fs::write(
            provider_dir.join("manifest.toml"),
            format!(
                "version = \"1.0.0\"\napi_version = \"0.1.0\"\n\n[address]\nname = \"{name}\"\nauthor = \"{}\"\nregistry = \"registry.example\"\n\n[capabilities]\nfilesystem = false\nnetwork = false\nenvironment = false\nprocess = false\n",
                directory.split('/').next().unwrap()
            ),
        )
        .unwrap();
    }
    let engine = Engine::from_project_root(&project.0).unwrap();
    let removed = engine
        .remove_provider("registry.example/hashicorp/local")
        .unwrap();
    assert_eq!(removed.address.name, "local");
    assert!(!project.0.join(".strata/providers/hashicorp/local").exists());
    assert!(!project.0.join(".strata/providers/hashicorp").exists());
    assert!(project.0.join(".strata/providers/example/other").exists());
    assert!(engine.remove_provider("missing").is_err());
    for invalid in ["", " ", "/local", "hashicorp/", "a/b/c/d", "../local"] {
        let error = engine.remove_provider(invalid).unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid provider address"),
            "expected invalid provider address error for `{invalid}`, got `{error:#}`"
        );
    }
}

#[test]
#[cfg(unix)]
fn provider_removal_handles_terraform_installations_and_preserves_project_files() {
    use std::os::unix::fs::PermissionsExt;

    let project = TestProject::new();
    let strata_dir = project.0.join(".strata");
    fs::create_dir_all(&strata_dir).unwrap();
    fs::write(strata_dir.join("config.toml"), "# keep config\n").unwrap();
    fs::write(strata_dir.join("state.json"), "{\"version\":1}\n").unwrap();

    // New layout: .strata/terraform-providers/hashicorp/local
    let local_dir = strata_dir.join("terraform-providers/hashicorp/local");
    fs::create_dir_all(&local_dir).unwrap();
    let local_bin = local_dir.join("provider");
    fs::write(&local_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&local_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        local_dir.join("manifest.toml"),
        "version = \"2.9.1\"\nplatform = \"linux_amd64\"\nexecutable = \"provider\"\n\n[address]\nname = \"local\"\nauthor = \"hashicorp\"\nregistry = \"registry.terraform.io\"\n",
    )
    .unwrap();

    // Unrelated Terraform provider in the same namespace
    let random_dir = strata_dir.join("terraform-providers/hashicorp/random");
    fs::create_dir_all(&random_dir).unwrap();
    let random_bin = random_dir.join("provider");
    fs::write(&random_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&random_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        random_dir.join("manifest.toml"),
        "version = \"3.6.0\"\nplatform = \"linux_amd64\"\nexecutable = \"provider\"\n\n[address]\nname = \"random\"\nauthor = \"hashicorp\"\nregistry = \"registry.terraform.io\"\n",
    )
    .unwrap();

    // Legacy flat layout: .strata/terraform-providers/legacy
    let legacy_dir = strata_dir.join("terraform-providers/legacy");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_bin = legacy_dir.join("provider");
    fs::write(&legacy_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&legacy_bin, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        legacy_dir.join("manifest.toml"),
        "version = \"1.0.0\"\nplatform = \"linux_amd64\"\nexecutable = \"provider\"\nname = \"legacy\"\nauthor = \"example\"\nregistry = \"registry.terraform.io\"\n",
    )
    .unwrap();

    let engine = Engine::from_project_root(&project.0).unwrap();
    let removed = engine.remove_provider("hashicorp/local").unwrap();
    assert_eq!(removed.address.name, "local");
    assert!(!local_dir.exists());
    assert!(random_dir.exists());
    assert!(legacy_dir.exists());
    assert_eq!(
        fs::read_to_string(strata_dir.join("config.toml")).unwrap(),
        "# keep config\n"
    );
    assert_eq!(
        fs::read_to_string(strata_dir.join("state.json")).unwrap(),
        "{\"version\":1}\n"
    );

    let removed_legacy = engine.remove_provider("example/legacy").unwrap();
    assert_eq!(removed_legacy.address.name, "legacy");
    assert!(!legacy_dir.exists());
    assert!(random_dir.exists());
}

#[test]
fn plan_uses_desired_configuration_and_current_state() {
    let project = TestProject::new();
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(
        project.0.join("main.strata"),
        r#"resource("bucket", "demo", {"name": "new"})"#,
    )
    .unwrap();
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::json!({
            "version": 1,
            "resources": [
                {
                    "address": "bucket.demo",
                    "resource_type": "bucket",
                    "attributes": {"name": "old"}
                },
                {
                    "address": "bucket.old",
                    "resource_type": "bucket",
                    "attributes": {"name": "stale"}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let providers = BTreeMap::from([(
        "storage".to_owned(),
        serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                "bucket": {
                    "attributes": {
                        "name": {"type": "string", "required": true}
                    }
                }
            }
        }))
        .unwrap(),
    )]);
    let mut engine = Engine {
        config_engine: StarlarkEngine::with_root_and_providers(&project.0, providers),
        project_root: project.0.clone(),
        providers: None,
        _provider_runtime: None,
        discover_providers: false,
    };

    let plan = block_on(engine.plan()).unwrap();

    assert_eq!(plan.changes.len(), 2);
    assert_eq!(
        plan.changes[0].operation,
        strata_planner::PlannerOperations::Update
    );
    assert_eq!(
        plan.changes[0].attribute_changes[0].current,
        Some(serde_json::json!("old"))
    );
    assert_eq!(
        plan.changes[0].attribute_changes[0].desired,
        Some(serde_json::json!("new"))
    );
    assert_eq!(
        plan.changes[1].operation,
        strata_planner::PlannerOperations::Delete
    );
    assert_eq!(plan.changes[1].resource_id.0, "bucket.old");
}

#[test]
fn plan_handles_initialized_project_with_no_resources() {
    let project = TestProject::new();
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(project.0.join("main.strata"), "").unwrap();
    fs::write(project.0.join(".strata/state.json"), r#"{"version":1}"#).unwrap();
    let mut engine = Engine {
        config_engine: StarlarkEngine::with_root(&project.0),
        project_root: project.0.clone(),
        providers: None,
        _provider_runtime: None,
        discover_providers: false,
    };

    let plan = block_on(engine.plan()).unwrap();

    assert!(plan.changes.is_empty());
}

#[test]
fn apply_creates_resource_and_persists_provider_state() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"resource("thing", "created", {"value": "new"})"#,
        Vec::new(),
        None,
    );

    assert_eq!(block_on(engine.plan()).unwrap().changes.len(), 1);
    let mut stages = Vec::new();
    let summary =
        block_on(engine.apply_with_progress_and_status(|_| {}, |stage| stages.push(stage)))
            .unwrap();

    assert_eq!(summary.created, 1);
    assert_eq!(stages, ["Planning...", "Applying..."]);
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state_with_result(
            "thing.created",
            "new",
            "created"
        )]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Create, "thing.created".to_owned())]
    );
}

#[test]
fn apply_passes_sensitive_values_to_provider_without_persisting_them() {
    let project = TestProject::new();
    let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let configuration = r#"
resource("thing", "secret", {
    "value": "prefix-" + secret("CARGO_MANIFEST_DIR"),
})
"#;
    let (mut engine, calls) = apply_test_engine(&project, configuration, vec![], None);

    block_on(engine.apply()).unwrap();

    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(ResourceOperation::Create, "thing.secret".to_owned())]
    );
    let state_contents = fs::read_to_string(project.0.join(".strata/state.json")).unwrap();
    let state = persisted_resources(&project);
    assert!(
        state.len() == 1
            && !state[0].attributes.contains_key("value")
            && state[0].sensitive_attributes.contains("value"),
        "state did not preserve sensitivity metadata while omitting the value"
    );
    assert!(
        !state_contents.contains(&expected),
        "persisted state contains a sensitive value"
    );
    assert!(
        !format!("{:?}", state[0]).contains(&expected),
        "resource state debug output exposed a sensitive value"
    );
}

#[test]
fn loading_state_removes_previously_persisted_sensitive_values() {
    let project = TestProject::new();
    let secret = "previously-persisted-secret";
    let sensitive_state = ResourceState {
        sensitive_attributes: std::collections::BTreeSet::from(["value".to_owned()]),
        ..resource_state("thing.secret", secret)
    };
    let (engine, _) = apply_test_engine(
        &project,
        r#"resource("thing", "secret", {"value": "current"})"#,
        vec![sensitive_state],
        None,
    );

    let loaded = engine.load_state().unwrap();

    assert_eq!(loaded[0].attributes["value"], secret);
    let state_contents = fs::read_to_string(project.0.join(".strata/state.json")).unwrap();
    assert!(
        !state_contents.contains(secret),
        "loading state did not remove the previously persisted sensitive value"
    );
}

#[test]
fn apply_redacts_sensitive_values_from_provider_errors() {
    let project = TestProject::new();
    let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let configuration = r#"
resource("thing", "secret", {
    "value": "prefix-" + secret("CARGO_MANIFEST_DIR"),
})
"#;
    let (mut engine, _) = apply_test_engine(&project, configuration, vec![], Some("thing.secret"));

    let error = block_on(engine.apply()).unwrap_err();
    let message = format!("{error:#}");

    assert!(message.contains("failed to execute Create"));
    assert!(message.contains("thing.secret"));
    assert!(
        !message.contains(&expected),
        "provider error exposed a sensitive value"
    );
    assert!(persisted_resources(&project).is_empty());
}

#[test]
fn apply_persists_sensitivity_metadata_for_noop_resources() {
    let project = TestProject::new();
    let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let configuration = r#"
resource("thing", "same", {
    "value": secret("CARGO_MANIFEST_DIR"),
})
"#;
    let (mut engine, calls) = apply_test_engine(
        &project,
        configuration,
        vec![resource_state("thing.same", &expected)],
        None,
    );

    block_on(engine.apply()).unwrap();

    assert!(calls.lock().unwrap().is_empty());
    assert!(
        persisted_resources(&project)[0]
            .sensitive_attributes
            .contains("value")
    );
}

#[test]
fn apply_updates_existing_resource_state() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"resource("thing", "existing", {"value": "new"})"#,
        vec![resource_state("thing.existing", "old")],
        None,
    );

    let summary = block_on(engine.apply()).unwrap();

    assert_eq!(summary.updated, 1);
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state_with_result(
            "thing.existing",
            "new",
            "updated"
        )]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Update, "thing.existing".to_owned())]
    );
}

#[test]
fn plan_marks_schema_replacement_and_apply_recreates_resource() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"resource("thing", "replace", {"value": "new"})"#,
        vec![resource_state("thing.replace", "old")],
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let plan = block_on(engine.plan()).unwrap();
    assert_eq!(plan.changes[0].operation, PlannerOperations::Replace);
    assert_eq!(plan.changes[0].replacement_attributes, ["value"]);

    let summary = block_on(engine.apply()).unwrap();

    assert_eq!(summary.created, 1);
    assert_eq!(summary.deleted, 1);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.replace".to_owned()),
            (ResourceOperation::Create, "thing.replace".to_owned())
        ]
    );
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state_with_result(
            "thing.replace",
            "new",
            "created"
        )]
    );
}

#[test]
fn replacement_delete_failure_keeps_existing_state() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine_with_failure(
        &project,
        r#"resource("thing", "replace", {"value": "new"})"#,
        vec![resource_state("thing.replace", "old")],
        Some("thing.replace"),
        Some(ResourceOperation::Delete),
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let error = block_on(engine.apply()).unwrap_err();

    assert!(format!("{error:#}").contains("failed to destroy existing resource"));
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state("thing.replace", "old")]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Delete, "thing.replace".to_owned())]
    );
}

#[test]
fn create_before_destroy_replacement_creates_first_and_records_new_state() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"resource("thing", "replace", {"value": "new"}, create_before_destroy = True)"#,
        vec![resource_state("thing.replace", "old")],
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    block_on(engine.apply()).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Create, "thing.replace".to_owned()),
            (ResourceOperation::Delete, "thing.replace".to_owned())
        ]
    );
    let mut expected = resource_state_with_result("thing.replace", "new", "created");
    expected.create_before_destroy = true;
    assert_eq!(persisted_resources(&project), vec![expected]);
}

#[test]
fn create_before_destroy_create_failure_keeps_old_state_and_never_deletes_it() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine_with_failure(
        &project,
        r#"resource("thing", "replace", {"value": "new"}, create_before_destroy = True)"#,
        vec![resource_state("thing.replace", "old")],
        Some("thing.replace"),
        Some(ResourceOperation::Create),
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    assert!(block_on(engine.apply()).is_err());
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state("thing.replace", "old")]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Create, "thing.replace".to_owned())]
    );
}

#[test]
fn create_before_destroy_delete_failure_keeps_new_state_recorded() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine_with_failure(
        &project,
        r#"resource("thing", "replace", {"value": "new"}, create_before_destroy = True)"#,
        vec![resource_state("thing.replace", "old")],
        Some("thing.replace"),
        Some(ResourceOperation::Delete),
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let error = block_on(engine.apply()).unwrap_err();
    assert!(format!("{error:#}").contains("prior instance may remain"));
    let mut expected = resource_state_with_result("thing.replace", "new", "created");
    expected.create_before_destroy = true;
    assert_eq!(persisted_resources(&project), vec![expected]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Create, "thing.replace".to_owned()),
            (ResourceOperation::Delete, "thing.replace".to_owned())
        ]
    );
}

#[test]
fn replacement_respects_dependency_ordering_for_create_before_destroy_and_deletes() {
    // 1. When A is replaced (create_before_destroy = True) and B depends on A and updates,
    //    A must complete replacement (Create then Delete) before B updates.
    let project = TestProject::new();
    let mut dependent_state = resource_state("thing.dependent", "old-dep");
    dependent_state
        .depends_on
        .push(ResourceId("thing.base".to_owned()));
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"
resource("thing", "base", {"value": "new"}, create_before_destroy = True)
resource("thing", "dependent", {"value": "new-dep"}, depends_on = ["thing.base"])
"#,
        vec![resource_state("thing.base", "old"), dependent_state],
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let plan = block_on(engine.plan()).unwrap();
    assert!(plan.changes[0].create_before_destroy);
    assert!(!plan.changes[1].create_before_destroy);

    block_on(engine.apply()).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Create, "thing.base".to_owned()),
            (ResourceOperation::Delete, "thing.base".to_owned()),
            (ResourceOperation::Delete, "thing.dependent".to_owned()),
            (ResourceOperation::Create, "thing.dependent".to_owned()),
        ]
    );

    // 2. When a dependent is deleted and its dependency is replaced (destroy-before-create),
    //    the deleted dependent is removed before the dependency is destroyed for replacement.
    let delete_project = TestProject::new();
    let mut doomed_dependent = resource_state("thing.doomed", "old");
    doomed_dependent
        .depends_on
        .push(ResourceId("thing.base".to_owned()));
    let (mut engine, calls) = apply_test_engine(
        &delete_project,
        r#"resource("thing", "base", {"value": "new"})"#,
        vec![resource_state("thing.base", "old"), doomed_dependent],
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    block_on(engine.apply()).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.doomed".to_owned()),
            (ResourceOperation::Delete, "thing.base".to_owned()),
            (ResourceOperation::Create, "thing.base".to_owned()),
        ]
    );
}

#[test]
fn state_remove_preserves_unrelated_resources_and_rejects_invalid_addresses() {
    let project = TestProject::new();
    let first = resource_state("thing.first", "one");
    let second = resource_state("thing.second", "two");
    fs::create_dir_all(project.0.join(".strata")).unwrap();
    fs::write(
        project.0.join(".strata/state.json"),
        serde_json::to_vec(&StateFile {
            version: 1,
            resources: vec![first, second.clone()],
        })
        .unwrap(),
    )
    .unwrap();
    let engine = Engine::from_project_root(&project.0).unwrap();

    assert!(engine.state_remove("").is_err());
    assert!(engine.state_remove("bad address").is_err());
    assert!(engine.state_remove("thing.missing").is_err());

    engine.state_remove("thing.first").unwrap();
    assert_eq!(persisted_resources(&project), vec![second]);
}

#[test]
fn replacement_create_failure_keeps_absence_when_restoration_also_fails() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine_with_failure(
        &project,
        r#"resource("thing", "replace", {"value": "new"})"#,
        vec![resource_state("thing.replace", "old")],
        Some("thing.replace"),
        Some(ResourceOperation::Create),
        None,
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let error = block_on(engine.apply()).unwrap_err();

    assert!(format!("{error:#}").contains("restoring the prior resource also failed"));
    assert!(persisted_resources(&project).is_empty());
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.replace".to_owned()),
            (ResourceOperation::Create, "thing.replace".to_owned()),
            (ResourceOperation::Create, "thing.replace".to_owned()),
        ]
    );
}

#[test]
fn replacement_create_failure_restores_prior_resource_when_possible() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine_with_failure(
        &project,
        r#"resource("thing", "replace", {"value": "new"})"#,
        vec![resource_state("thing.replace", "old")],
        None,
        None,
        Some("new"),
    );
    engine
        .providers
        .as_mut()
        .unwrap()
        .get_mut("test")
        .unwrap()
        .schema
        .resource_schemas
        .get_mut("thing")
        .unwrap()
        .attributes
        .get_mut("value")
        .unwrap()
        .requires_replace = true;

    let error = block_on(engine.apply()).unwrap_err();

    assert!(format!("{error:#}").contains("the prior resource was restored"));
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state_with_result(
            "thing.replace",
            "old",
            "created"
        )]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.replace".to_owned()),
            (ResourceOperation::Create, "thing.replace".to_owned()),
            (ResourceOperation::Create, "thing.replace".to_owned()),
        ]
    );
}

#[test]
fn destroy_continues_when_a_resource_has_no_installed_provider() {
    let project = TestProject::new();
    let mut unsupported = resource_state("unknown.resource", "unknown");
    unsupported.resource_type = ResourceType("unavailable".to_owned());
    let remaining = resource_state("thing.remaining", "remaining");
    let (mut engine, calls) =
        apply_test_engine(&project, "", vec![unsupported.clone(), remaining], None);

    let error = block_on(engine.destroy()).unwrap_err();

    assert!(format!("{error:#}").contains("1 of 2 resources destroyed"));
    assert!(format!("{error:#}").contains("unknown.resource"));
    assert_eq!(persisted_resources(&project), vec![unsupported]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Delete, "thing.remaining".to_owned())]
    );
}

#[test]
fn apply_deletes_resource_and_removes_it_from_state() {
    let project = TestProject::new();
    let (mut engine, calls) =
        apply_test_engine(&project, "", vec![resource_state("thing.old", "old")], None);

    let summary = block_on(engine.apply()).unwrap();

    assert_eq!(summary.deleted, 1);
    assert!(persisted_resources(&project).is_empty());
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Delete, "thing.old".to_owned())]
    );
}

#[test]
fn destroy_deletes_tracked_resources_without_parsing_configuration() {
    let project = TestProject::new();
    let resources = vec![
        resource_state("thing.first", "first"),
        resource_state("thing.second", "second"),
    ];
    let (mut engine, calls) = apply_test_engine(&project, "resource(", resources, None);
    let mut progress = Vec::new();

    let destroyed =
        block_on(engine.destroy_with_progress(|entry| progress.push(entry.clone()))).unwrap();

    assert_eq!(destroyed, 2);
    assert!(persisted_resources(&project).is_empty());
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.first".to_owned()),
            (ResourceOperation::Delete, "thing.second".to_owned())
        ]
    );
    assert_eq!(progress.len(), 2);
    assert!(progress.iter().all(|entry| entry.action == "destroyed"));
}

#[test]
fn destroy_orders_dependents_before_their_dependencies() {
    let project = TestProject::new();
    let dependency = resource_state("thing.dependency", "dependency");
    let mut dependent = resource_state("thing.dependent", "dependent");
    dependent.depends_on.push(dependency.address.clone());
    let (mut engine, calls) = apply_test_engine(&project, "", vec![dependency, dependent], None);

    assert_eq!(block_on(engine.destroy()).unwrap(), 2);

    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.dependent".to_owned()),
            (ResourceOperation::Delete, "thing.dependency".to_owned())
        ]
    );
}

#[test]
fn destroy_failure_keeps_dependencies_of_failed_resources_tracked() {
    let project = TestProject::new();
    let dependency = resource_state("thing.dependency", "dependency");
    let mut dependent = resource_state("thing.dependent", "dependent");
    dependent.depends_on.push(dependency.address.clone());
    let (mut engine, calls) = apply_test_engine(
        &project,
        "",
        vec![dependency.clone(), dependent.clone()],
        Some("thing.dependent"),
    );

    let error = block_on(engine.destroy()).unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("thing.dependent"));
    assert!(message.contains("not destroyed because dependent resource"));
    assert_eq!(persisted_resources(&project), vec![dependency, dependent]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![(ResourceOperation::Delete, "thing.dependent".to_owned())]
    );
}

#[test]
fn destroy_preserves_state_after_a_later_provider_failure() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        "",
        vec![
            resource_state("thing.first", "first"),
            resource_state("thing.second", "second"),
        ],
        Some("thing.second"),
    );

    let error = block_on(engine.destroy()).unwrap_err();

    assert!(format!("{error:#}").contains("thing.second: failed to destroy using provider"));
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state("thing.second", "second")]
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (ResourceOperation::Delete, "thing.first".to_owned()),
            (ResourceOperation::Delete, "thing.second".to_owned())
        ]
    );
}

#[test]
fn apply_does_not_invoke_provider_for_noop_resources() {
    let project = TestProject::new();
    let (mut engine, calls) = apply_test_engine(
        &project,
        r#"resource("thing", "same", {"value": "same"})"#,
        vec![resource_state("thing.same", "same")],
        None,
    );
    let state_path = project.0.join(".strata/state.json");
    let original_state = fs::read(&state_path).unwrap();

    let summary = block_on(engine.apply()).unwrap();

    let final_state: serde_json::Value =
        serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();

    let original_state: serde_json::Value = serde_json::from_slice(&original_state).unwrap();

    assert_eq!(summary, ApplySummary::default());
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(final_state, original_state);
}

#[test]
fn provider_failure_does_not_corrupt_persisted_state() {
    let project = TestProject::new();
    let (mut engine, _) = apply_test_engine(
        &project,
        r#"resource("thing", "existing", {"value": "new"})"#,
        vec![resource_state("thing.existing", "old")],
        Some("thing.existing"),
    );
    let state_path = project.0.join(".strata/state.json");
    let original_state = fs::read(&state_path).unwrap();

    let error = block_on(engine.apply()).unwrap_err();

    assert!(format!("{error:#}").contains("failed to execute Update"));
    assert!(format!("{error:#}").contains("thing.existing"));
    assert_eq!(fs::read(state_path).unwrap(), original_state);
}

#[test]
fn apply_preserves_successful_operations_when_a_later_operation_fails() {
    let project = TestProject::new();
    let (mut engine, _) = apply_test_engine(
        &project,
        r#"
resource("thing", "first", {"value": "first"})
resource("thing", "second", {"value": "second"})
"#,
        Vec::new(),
        Some("thing.second"),
    );

    let error = block_on(engine.apply()).unwrap_err();

    assert!(format!("{error:#}").contains("thing.second"));
    assert_eq!(
        persisted_resources(&project),
        vec![resource_state_with_result(
            "thing.first",
            "first",
            "created"
        )]
    );
}

#[test]
fn init_creates_project_files_under_configured_project_root() {
    let project = TestProject::new();
    let engine = Engine::from_project_root(&project.0).unwrap();

    engine.init().unwrap();

    assert!(project.0.join(".strata/providers").is_dir());
    assert!(project.0.join(".strata/terraform-providers").is_dir());
    assert!(project.0.join(".strata/state.json").is_file());
    assert!(project.0.join(".strata/config.toml").is_file());
    assert!(project.0.join("main.strata").is_file());
    assert!(matches!(
        engine.init(),
        Err(EngineError::AlreadyInitialized)
    ));
}
