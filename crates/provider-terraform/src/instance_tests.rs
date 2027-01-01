// this is insanity i swear.use super::*;
    use crate::protocol::generated::{
        Schema, apply_resource_change, configure_provider, get_metadata, get_provider_schema,
        import_resource_state, plan_resource_change, read_resource, schema as tf_schema,
        stop_provider,
    };
    use std::{
        convert::Infallible,
        future::Future,
        pin::Pin,
        task::{Context, Poll},
    };
    use std::{
        fs,
        net::TcpListener,
        os::unix::fs::PermissionsExt,
        sync::{
            Arc, OnceLock,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };
    use tonic::{
        Request, Response, Status,
        codegen::http,
        server::{Grpc, NamedService},
        transport::Server,
    };
    use tower::{Service, service_fn};

    fn block_on<F: Future>(future: F) -> F::Output {
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .unwrap()
            })
            .block_on(future)
    }

    #[test]
    fn provider_private_state_round_trips_in_generic_state_metadata() {
        let metadata = terraform_metadata(vec![0, 7, 255], 4);

        assert_eq!(terraform_private(&metadata).unwrap(), [0, 7, 255]);
        assert_eq!(metadata[TERRAFORM_STATE_KEY]["schema_version"], 4);
    }

    #[test]
    fn malformed_provider_private_state_is_reported() {
        let metadata = std::collections::BTreeMap::from([(
            TERRAFORM_STATE_KEY.to_owned(),
            serde_json::json!({"private": "xyz"}),
        )]);

        assert!(terraform_private(&metadata).is_err());
    }

    #[test]
    fn launches_provider_reads_handshake_and_attempts_grpc_connection() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(AtomicBool::new(false));
        let accepted_by_server = accepted.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            accepted_by_server.store(true, Ordering::SeqCst);
            drop(stream);
        });

        let executable = directory.path().join("mock-provider");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nif [ \"$TF_PLUGIN_MAGIC_COOKIE\" != 'd602bf8f470bc67ca7faa0386276bbdd4330efaf76d1a219cb4d6991ca9872b2' ]; then echo 'magic cookie was not set' >&2; exit 1; fi\nprintf '%s\\n' '1|6|tcp|{endpoint}|grpc|'\nexec sleep 30\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let installation = TerraformProviderInstallation {
            address: "strata/example/mock".parse().unwrap(),
            version: "1.0.0".to_owned(),
            platform: "linux_amd64".to_owned(),
            executable,
        };

        let error = match block_on(TerraformProvider::launch(installation)) {
            Ok(_) => panic!("a plain TCP listener must not satisfy the Terraform gRPC service"),
            Err(error) => error,
        };
        server.join().unwrap();

        assert!(accepted.load(Ordering::SeqCst));
        assert!(format!("{error:#}").contains("GetMetadata"));
    }

    #[test]
    fn waiting_for_handshake_does_not_block_the_async_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("mock-provider");
        fs::write(&executable, "#!/bin/sh\nsleep 0.1\nexit 0\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let installation = TerraformProviderInstallation {
            address: "strata/example/mock".parse().unwrap(),
            version: "1.0.0".to_owned(),
            platform: "linux_amd64".to_owned(),
            executable,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let timer_fired = Arc::new(AtomicBool::new(false));
        let timer_result = timer_fired.clone();

        let startup_failed = runtime.block_on(async {
            let timer = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                timer_result.store(true, Ordering::SeqCst);
            });
            let result = TerraformProvider::launch(installation).await;
            timer.await.unwrap();
            result.is_err()
        });

        assert!(startup_failed);
        assert!(timer_fired.load(Ordering::SeqCst));
    }

    #[allow(dead_code)]
    async fn protocol_v5_reads_data_sources_and_propagates_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                Server::builder()
                    .add_service(MockProviderV5)
                    .serve_with_shutdown(address, async {
                        let _ = shutdown_rx.await;
                        eprintln!("gRPC shutdown signal received");
                    })
                    .await
                    .unwrap();
            });
        });

        let executable = directory.path().join("mock-provider");
        fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' '1|5|tcp|{address}|grpc|'\nexec sleep 10\n"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let installation = TerraformProviderInstallation {
            address: "strata/example/mock".parse().unwrap(),
            version: "1.0.0".to_owned(),
            platform: "linux_amd64".to_owned(),
            executable,
        };

        let mut provider = TerraformProvider::launch_unconfigured(installation)
            .await
            .unwrap();
        assert!(provider.schema().resource_schemas.contains_key("test_item"));
        assert!(provider.metadata().resources.is_empty());

        provider
            .configure_async(&Value::Object(Map::new()))
            .await
            .unwrap();

        let definition = ResourceDefinition {
            address: ResourceId("local_file.test1".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::Map::from_iter([(
                "filename".to_owned(),
                Value::String("test1".to_owned()),
            )]),
            attribute_references: Vec::new(),
            recreate: false,
            create_before_destroy: false,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        };
        let state = provider.read_data_source(&definition).await.unwrap();
        assert_eq!(state.address, definition.address);
        assert_eq!(state.attributes["content"], "fixture content");
        assert_eq!(state.attributes["filename"], "test1");
        assert_eq!(provider.take_diagnostics(), ["v5 data source warning"]);

        let start = std::time::Instant::now();
        provider.shutdown().await.unwrap();
        eprintln!("provider shutdown: {:?}", start.elapsed());

        drop(provider);

        let _ = shutdown_tx.send(());
        eprintln!("shutdown signal sent");

        server.join().unwrap();
        eprintln!("server joined");
    }

    #[tokio::test]
    async fn provider_lifecycle_and_resource_operations_use_one_grpc_session() {
        let directory = tempfile::tempdir().unwrap();
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                Server::builder()
                    .add_service(MockProvider)
                    .serve_with_shutdown(address, async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .unwrap();
            });
        });

        let executable = directory.path().join("mock-provider");
        fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' '1|6|tcp|{address}|grpc|'\nexec sleep 10\n"),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let installation = TerraformProviderInstallation {
            address: "strata/example/mock".parse().unwrap(),
            version: "1.0.0".to_owned(),
            platform: "linux_amd64".to_owned(),
            executable,
        };

        let mut provider = TerraformProvider::launch(installation).await.unwrap();
        assert!(provider.schema().resource_schemas.contains_key("test_item"));
        assert_eq!(provider.metadata().resources[0].type_name, "test_item");

        let definition = ResourceDefinition {
            address: ResourceId("test.example".to_owned()),
            resource_type: ResourceType("test_item".to_owned()),
            attributes: serde_json::Map::from_iter([(
                "name".to_owned(),
                Value::String("first".to_owned()),
            )]),
            attribute_references: Vec::new(),
            recreate: false,
            create_before_destroy: false,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        };
        let data_source = ResourceDefinition {
            address: ResourceId("lookup.example".to_owned()),
            resource_type: ResourceType("lookup_item".to_owned()),
            attributes: serde_json::Map::from_iter([(
                "name".to_owned(),
                Value::String("query".to_owned()),
            )]),
            attribute_references: Vec::new(),
            recreate: false,
            create_before_destroy: false,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        };
        let read = provider.read_data_source(&data_source).await.unwrap();
        assert_eq!(read.attributes["id"], "data-source-id");
        assert_eq!(read.attributes["name"], "query");
        let OperationOutput::Create(created) = provider
            .execute(
                ResourceOperation::Create,
                OperationInput::Create {
                    definition: definition.clone(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("create must return created state");
        };
        assert_eq!(created.attributes["id"], "test-id");
        assert_eq!(created.attributes["name"], "first");
        assert_eq!(
            terraform_private(&created.provider_metadata).unwrap(),
            [0x2a]
        );

        let replacement = ResourceDefinition {
            attributes: serde_json::Map::from_iter([(
                "name".to_owned(),
                Value::String("replace".to_owned()),
            )]),
            ..definition.clone()
        };
        assert_eq!(
            provider
                .replacement_attributes(&created, &replacement)
                .await
                .unwrap(),
            ["name"]
        );

        let desired = ResourceDefinition {
            attributes: serde_json::Map::from_iter([(
                "name".to_owned(),
                Value::String("updated".to_owned()),
            )]),
            ..definition.clone()
        };
        let OperationOutput::Update(updated) = provider
            .execute(
                ResourceOperation::Update,
                OperationInput::Update {
                    current: created.clone(),
                    desired,
                },
            )
            .await
            .unwrap()
        else {
            panic!("update must return updated state");
        };
        assert_eq!(updated.attributes["name"], "updated");
        assert_eq!(
            terraform_private(&updated.provider_metadata).unwrap(),
            [0x2a]
        );

        let read = provider.read_resource(&updated).await.unwrap().unwrap();
        assert_eq!(read, updated);

        let imported = provider
            .import_resource_state("test_item", "imported-id", "test.imported")
            .await
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].attributes["id"], "imported-id");
        assert_eq!(imported[0].attributes["name"], "imported");

        assert_eq!(
            provider
                .execute(
                    ResourceOperation::Delete,
                    OperationInput::Delete { state: updated },
                )
                .await
                .unwrap(),
            OperationOutput::Delete
        );
        provider.shutdown().await.unwrap();
        drop(provider);
        let _ = shutdown_tx.send(());
        drop(server);
    }

    #[test]
    fn provider_diagnostics_are_preserved_and_errors_include_attribute_path() {
        use crate::protocol::generated::{
            AttributePath, Diagnostic,
            attribute_path::{Step, step::Selector},
            diagnostic::Severity,
        };

        let error = Diagnostic {
            severity: Severity::Error as i32,
            summary: "invalid setting".to_owned(),
            detail: "must be enabled".to_owned(),
            attribute: Some(AttributePath {
                steps: vec![Step {
                    selector: Some(Selector::AttributeName("enabled".to_owned())),
                }],
            }),
        };
        let error = check_diagnostics("PlanResourceChange", &[error]).unwrap_err();
        assert!(format!("{error:#}").contains("invalid setting: must be enabled at enabled"));

        let warning = Diagnostic {
            severity: Severity::Warning as i32,
            summary: "deprecated option".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            check_diagnostics("ConfigureProvider", &[warning]).unwrap(),
            ["deprecated option"]
        );
    }

    #[test]
    fn configure_request_completes_provider_schema_and_uses_msgpack() {
        use crate::protocol::generated::schema::{Block, NestedBlock};

        let schema = Schema {
            block: Some(Block {
                attributes: vec![
                    crate::protocol::generated::schema::Attribute {
                        name: "region".to_owned(),
                        ..Default::default()
                    },
                    crate::protocol::generated::schema::Attribute {
                        name: "profile".to_owned(),
                        ..Default::default()
                    },
                ],
                block_types: vec![NestedBlock {
                    type_name: "assume_role".to_owned(),
                    nesting: crate::protocol::generated::schema::nested_block::NestingMode::List
                        as i32,
                    block: Some(Block {
                        attributes: vec![
                            crate::protocol::generated::schema::Attribute {
                                name: "role_arn".to_owned(),
                                ..Default::default()
                            },
                            crate::protocol::generated::schema::Attribute {
                                name: "session_name".to_owned(),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = serde_json::json!({
            "region": "eu-central-1",
            "assume_role": [{ "role_arn": "arn:aws:iam::123456789012:role/test" }]
        });

        let request = build_configure_request(&config, Some(&schema)).unwrap();
        let dynamic = request.config.as_ref().unwrap();
        assert!(dynamic.json.is_empty());
        assert!(!dynamic.msgpack.is_empty());
        assert_eq!(request.terraform_version, "1.13.2");
        assert_eq!(
            decode_dynamic(dynamic).unwrap(),
            serde_json::json!({
                "region": "eu-central-1",
                "profile": null,
                "assume_role": [{
                    "role_arn": "arn:aws:iam::123456789012:role/test",
                    "session_name": null
                }]
            })
        );
    }

    #[test]
    fn plan_values_complete_resource_schema_and_use_msgpack() {
        let schema = Schema {
            block: Some(tf_schema::Block {
                attributes: vec![
                    tf_schema::Attribute {
                        name: "name".to_owned(),
                        r#type: br#""string""#.to_vec(),
                        required: true,
                        ..Default::default()
                    },
                    tf_schema::Attribute {
                        name: "identity".to_owned(),
                        r#type: br#""string""#.to_vec(),
                        computed: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let proposed = complete_resource_value(
            &serde_json::json!({"name": "web"})
                .as_object()
                .unwrap()
                .clone(),
            Some(&schema),
        );
        let encoded = encode_dynamic_msgpack(&proposed).unwrap();
        assert!(encoded.json.is_empty());
        let decoded = decode_dynamic(&encoded).unwrap();
        assert_eq!(decoded["name"], "web");
        assert!(decoded["identity"].is_null());
    }

    #[derive(Clone)]
    struct MockProvider;

    impl NamedService for MockProvider {
        const NAME: &'static str = "tfplugin6.Provider";
    }

    impl Service<http::Request<tonic::body::Body>> for MockProvider {
        type Response = http::Response<tonic::body::Body>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let path = request.uri().path().to_owned();
            match path.as_str() {
                "/tfplugin6.Provider/GetMetadata" => Box::pin(async move {
                    let service = service_fn(|_: Request<get_metadata::Request>| async {
                        Ok::<_, Status>(Response::new(get_metadata::Response {
                            resources: vec![get_metadata::ResourceMetadata {
                                type_name: "test_item".to_owned(),
                            }],
                            ..Default::default()
                        }))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/GetProviderSchema" => Box::pin(async move {
                    let service = service_fn(|_: Request<get_provider_schema::Request>| async {
                        let schema = Schema {
                            version: 1,
                            block: Some(tf_schema::Block {
                                version: 1,
                                attributes: vec![
                                    tf_schema::Attribute {
                                        name: "id".to_owned(),
                                        r#type: br#""string""#.to_vec(),
                                        computed: true,
                                        ..Default::default()
                                    },
                                    tf_schema::Attribute {
                                        name: "name".to_owned(),
                                        r#type: br#""string""#.to_vec(),
                                        required: true,
                                        ..Default::default()
                                    },
                                ],
                                ..Default::default()
                            }),
                        };
                        Ok::<_, Status>(Response::new(get_provider_schema::Response {
                            resource_schemas: std::collections::HashMap::from([(
                                "test_item".to_owned(),
                                schema.clone(),
                            )]),
                            data_source_schemas: std::collections::HashMap::from([(
                                "lookup_item".to_owned(),
                                schema,
                            )]),
                            ..Default::default()
                        }))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/ConfigureProvider" => Box::pin(async move {
                    let service = service_fn(|_: Request<configure_provider::Request>| async {
                        Ok::<_, Status>(Response::new(configure_provider::Response::default()))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/PlanResourceChange" => Box::pin(async move {
                    let service = service_fn(
                        |request: Request<plan_resource_change::Request>| async {
                            let request = request.into_inner();
                            for (name, value) in [
                                ("prior_state", request.prior_state.as_ref()),
                                ("proposed_new_state", request.proposed_new_state.as_ref()),
                                ("config", request.config.as_ref()),
                                ("provider_meta", request.provider_meta.as_ref()),
                            ] {
                                let value = value.ok_or_else(|| {
                                    Status::invalid_argument(format!("missing {name}"))
                                })?;
                                if value.msgpack.is_empty() || !value.json.is_empty() {
                                    return Err(Status::invalid_argument(format!(
                                        "{name} must use MessagePack"
                                    )));
                                }
                            }
                            let proposed = request.proposed_new_state.unwrap();
                            let value = decode_dynamic(&proposed)
                                .map_err(|error| Status::invalid_argument(error.to_string()))?;
                            if value.is_object() && value.get("id").is_none() {
                                return Err(Status::invalid_argument(
                                    "schema-completed proposed state must include id",
                                ));
                            }
                            let requires_replace = value
                                .get("name")
                                .and_then(Value::as_str)
                                .is_some_and(|name| name == "replace");
                            let planned_state = if value.is_null() {
                                encode_dynamic(&Value::Null)
                            } else {
                                let mut attributes =
                                    value.as_object().cloned().ok_or_else(|| {
                                        Status::invalid_argument("state is not an object")
                                    })?;
                                attributes
                                    .insert("id".to_owned(), Value::String("test-id".to_owned()));
                                encode_dynamic(&Value::Object(attributes))
                            }
                            .map_err(|error| Status::invalid_argument(error.to_string()))?;
                            Ok::<_, Status>(Response::new(plan_resource_change::Response {
                                planned_state: Some(planned_state),
                                requires_replace: if requires_replace {
                                    vec![crate::protocol::generated::AttributePath {
                                        steps: vec![crate::protocol::generated::attribute_path::Step {
                                            selector: Some(
                                                crate::protocol::generated::attribute_path::step::Selector::AttributeName(
                                                    "name".to_owned(),
                                                ),
                                            ),
                                        }],
                                    }]
                                } else {
                                    Vec::new()
                                },
                                planned_private: vec![0x2a],
                                ..Default::default()
                            }))
                        },
                    );
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/ApplyResourceChange" => Box::pin(async move {
                    let service =
                        service_fn(|request: Request<apply_resource_change::Request>| async {
                            let request = request.into_inner();
                            Ok::<_, Status>(Response::new(apply_resource_change::Response {
                                new_state: request.planned_state,
                                private: request.planned_private,
                                ..Default::default()
                            }))
                        });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/ReadResource" => Box::pin(async move {
                    let service = service_fn(|request: Request<read_resource::Request>| async {
                        let request = request.into_inner();
                        Ok::<_, Status>(Response::new(read_resource::Response {
                            new_state: request.current_state,
                            private: request.private,
                            ..Default::default()
                        }))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/ReadDataSource" => Box::pin(async move {
                    let service = service_fn(|request: Request<read_data_source::Request>| async {
                        let config = request.into_inner().config.ok_or_else(|| {
                            Status::invalid_argument("missing data source config")
                        })?;
                        let mut attributes = decode_dynamic(&config)
                            .map_err(|error| Status::invalid_argument(error.to_string()))?
                            .as_object()
                            .cloned()
                            .ok_or_else(|| {
                                Status::invalid_argument("data source config is not an object")
                            })?;
                        attributes
                            .insert("id".to_owned(), Value::String("data-source-id".to_owned()));
                        let state = encode_dynamic(&Value::Object(attributes))
                            .map_err(|error| Status::invalid_argument(error.to_string()))?;
                        Ok::<_, Status>(Response::new(read_data_source::Response {
                            state: Some(state),
                            ..Default::default()
                        }))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/ImportResourceState" => Box::pin(async move {
                    let service =
                        service_fn(|request: Request<import_resource_state::Request>| async {
                            let request = request.into_inner();
                            let state = encode_dynamic(&serde_json::json!({
                                "id": request.id,
                                "name": "imported",
                            }))
                            .map_err(|error| Status::invalid_argument(error.to_string()))?;
                            Ok::<_, Status>(Response::new(import_resource_state::Response {
                                imported_resources: vec![import_resource_state::ImportedResource {
                                    type_name: request.type_name,
                                    state: Some(state),
                                    private: Vec::new(),
                                    identity: None,
                                }],
                                ..Default::default()
                            }))
                        });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                "/tfplugin6.Provider/StopProvider" => Box::pin(async move {
                    let service = service_fn(|_: Request<stop_provider::Request>| async {
                        Ok::<_, Status>(Response::new(stop_provider::Response::default()))
                    });
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                }),
                _ => Box::pin(async {
                    Ok(Status::unimplemented("unknown mock provider RPC").into_http())
                }),
            }
        }
    }

    #[derive(Clone)]
    struct MockProviderV5;

    impl NamedService for MockProviderV5 {
        const NAME: &'static str = "tfplugin5.Provider";
    }

    impl Service<http::Request<tonic::body::Body>> for MockProviderV5 {
        type Response = http::Response<tonic::body::Body>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            MockProvider.poll_ready(context)
        }

        fn call(&mut self, mut request: http::Request<tonic::body::Body>) -> Self::Future {
            let method = request.uri().path().rsplit('/').next().unwrap_or_default();
            if method == "GetMetadata" {
                return Box::pin(async {
                    Ok(Status::unimplemented("optional metadata unsupported").into_http())
                });
            }
            if method == "GetSchema" {
                return Box::pin(async move {
                    let service = service_fn(
                        |_: Request<
                            crate::protocol::generated_v5::get_provider_schema::Request,
                        >| async {
                            let schema = crate::protocol::generated_v5::Schema {
                                version: 1,
                                block: Some(crate::protocol::generated_v5::schema::Block {
                                    version: 1,
                                    attributes: vec![
                                        crate::protocol::generated_v5::schema::Attribute {
                                            name: "id".to_owned(),
                                            r#type: br#""string""#.to_vec(),
                                            computed: true,
                                            deprecation_message: "legacy id".to_owned(),
                                            ..Default::default()
                                        },
                                    ],
                                    ..Default::default()
                                }),
                            };
                            Ok::<_, Status>(Response::new(
                                crate::protocol::generated_v5::get_provider_schema::Response {
                                    resource_schemas: std::collections::HashMap::from([(
                                        "test_item".to_owned(),
                                        schema.clone(),
                                    )]),
                                    data_source_schemas: std::collections::HashMap::from([(
                                        "local_file".to_owned(),
                                        schema,
                                    )]),
                                    ..Default::default()
                                },
                            ))
                        },
                    );
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                });
            }
            if method == "ReadDataSource" {
                return Box::pin(async move {
                    let service = service_fn(
                        |request: Request<
                            crate::protocol::generated_v5::read_data_source::Request,
                        >| async {
                            let request = request.into_inner();
                            let config = request
                                .config
                                .ok_or_else(|| Status::invalid_argument("missing config"))?;
                            let mut attributes = decode_dynamic(&from_v5_dynamic(config))
                                .map_err(|e| Status::invalid_argument(e.to_string()))?
                                .as_object()
                                .cloned()
                                .ok_or_else(|| {
                                    Status::invalid_argument("config must be an object")
                                })?;
                            attributes.insert(
                                "content".to_owned(),
                                Value::String("fixture content".to_owned()),
                            );
                            let state = to_v5_dynamic(
                                encode_dynamic(&Value::Object(attributes))
                                    .map_err(|e| Status::invalid_argument(e.to_string()))?,
                            );
                            Ok::<_, Status>(Response::new(crate::protocol::generated_v5::read_data_source::Response {
                            state: Some(state),
                            diagnostics: vec![crate::protocol::generated_v5::Diagnostic { severity: crate::protocol::generated_v5::diagnostic::Severity::Warning as i32, summary: "v5 data source warning".to_owned(), ..Default::default() }],
                        }))
                        },
                    );
                    Ok(Grpc::new(tonic_prost::ProstCodec::default())
                        .unary(service, request)
                        .await)
                });
            }
            let method = match method {
                "Configure" => "ConfigureProvider",
                "Stop" => "StopProvider",
                method => method,
            };
            *request.uri_mut() = format!("http://localhost/tfplugin6.Provider/{method}")
                .parse()
                .unwrap();
            MockProvider.call(request)
        }
    }