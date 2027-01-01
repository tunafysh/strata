use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

struct TestProject(PathBuf);

impl TestProject {
    fn new() -> Self {
        let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("strata-config-test-{}-{id}", std::process::id()));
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
resource("bucket", "demo", {"name": lookup.demo.id, "other": lookup.other.id})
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
fn provider_type_namespace_supports_data_source_references() {
    let project = TestProject::new();
    project.write(
        "main.strata",
        r#"
data_source("aws_ami", "ubuntu", {"most_recent": True})
ami_id = aws_ami.ubuntu.id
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
fn provider_type_namespace_reports_unknown_names_unresolved_sources_and_missing_attributes() {
    let project = TestProject::new();
    let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
            "data_source_schemas": {"lookup": {"attributes": {"id": {"type": "string", "computed": true}}}}
        })).unwrap();
    let engine = StarlarkEngine::with_root_and_providers(
        &project.0,
        BTreeMap::from([("test".to_owned(), provider)]),
    );
    for (source, expected) in [
        ("x = missing.unknown", "Variable `missing` not found"),
        ("x = lookup.missing", "Unknown instance name `missing`"),
        (
            "data_source(\"lookup\", \"known\", {})\nx = lookup.known",
            "no attribute `known`",
        ),
        (
            "data_source(\"lookup\", \"known\", {})\nx = lookup.known.missing",
            "no attribute `missing`",
        ),
    ] {
        project.write("main.strata", source);
        if source.starts_with("data_source(") {
            if expected.contains("missing") {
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
fn data_is_not_a_global_reference_namespace() {
    let project = TestProject::new();
    project.write("main.strata", "value = data[\"lookup\"]\n");
    let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
        "data_source_schemas": {"lookup": {"attributes": {}}}
    }))
    .unwrap();
    let engine = StarlarkEngine::with_root_and_providers(
        &project.0,
        BTreeMap::from([("test".to_owned(), provider)]),
    );

    let error = engine.parse().unwrap_err();
    assert!(format!("{error:#}").contains("Variable `data` not found"));
}

#[test]
fn provider_type_namespace_results_are_read_only() {
    let project = TestProject::new();
    project.write(
        "main.strata",
        "data_source(\"lookup\", \"known\", {})\nlookup.known.id = \"changed\"\n",
    );
    let provider = serde_json::from_value::<ProviderSchema>(serde_json::json!({
        "data_source_schemas": {"lookup": {"attributes": {}}}
    }))
    .unwrap();
    let engine = StarlarkEngine::with_root_and_providers(
        &project.0,
        BTreeMap::from([("test".to_owned(), provider)]),
    );
    engine.collect_data_sources().unwrap();
    engine.set_data_source_results(BTreeMap::from([(
        "lookup.known".to_owned(),
        serde_json::json!({"id": "value"}),
    )]));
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

    let error =
        evaluate_resource(r#"resource("bucket", "demo", {"name": 42})"#, providers).unwrap_err();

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
        definition.attributes["combined"].as_str() == Some(format!("prefix-{expected}").as_str())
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
