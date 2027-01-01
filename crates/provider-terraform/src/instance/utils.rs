use std::{env, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use hyper_util::rt::TokioIo;
use prost::Message;
use serde_json::{Map, Value};
use strata_core::{
    resource::{ResourceId, ResourceState, ResourceType},
    schema::ProviderSchema,
};
use tokio::{
    io::{self, AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::Instant,
};
use tonic::{
    client::Grpc,
    codegen::http::uri::PathAndQuery,
    transport::{Channel, Endpoint},
};
use tower::service_fn;
use tracing::{debug, warn};

use crate::{
    discovery::TerraformProviderInstallation,
    protocol::{
        generated::{
            ClientCapabilities, RawState, configure_provider,
            get_metadata::{self, Response as GetMetadataResponse},
            get_provider_schema, upgrade_resource_state,
        },
        generated_v5::{self, Diagnostic},
        handshake::{Handshake, MAGIC_COOKIE_KEY, MAGIC_COOKIE_VALUE},
    },
    value::{decode_dynamic, encode_dynamic_msgpack, hex_decode, hex_encode},
};

use super::{ChildGuard, SHUTDOWN_TIMEOUT, STARTUP_TIMEOUT, TF_VERSION};

/// Key used to store Terraform-specific state metadata.
pub(super) const TERRAFORM_STATE_KEY: &str = "terraform";

/// Maximum encoded gRPC message size accepted by the provider client.
const MAX_GRPC_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Converts a protocol v6 dynamic value into its protocol v5 equivalent.
///
/// Both versions carry the same JSON and MessagePack payloads, so no
/// serialization or decoding is necessary.
pub(super) fn to_v5_dynamic(
    value: crate::protocol::generated::DynamicValue,
) -> generated_v5::DynamicValue {
    generated_v5::DynamicValue {
        json: value.json,
        msgpack: value.msgpack,
    }
}

/// Converts a protocol v5 dynamic value into the normalized v6 representation.
pub(super) fn from_v5_dynamic(
    value: generated_v5::DynamicValue,
) -> crate::protocol::generated::DynamicValue {
    crate::protocol::generated::DynamicValue {
        json: value.json,
        msgpack: value.msgpack,
    }
}

/// Builds the ConfigureProvider request after filling in omitted schema fields.
pub(super) fn build_configure_request(
    provider_config: &Value,
    provider_schema: Option<&crate::protocol::generated::Schema>,
) -> Result<configure_provider::Request> {
    debug!(
        rpc = "ConfigureProvider",
        config_empty = config_is_empty(provider_config),
        config_structure = %describe_config(provider_config),
        "encoding Terraform provider configuration (values redacted)"
    );

    let config = complete_provider_config(provider_config, provider_schema)
        .context("failed to complete Terraform provider configuration from schema")?;

    let config = encode_dynamic_msgpack(&config)
        .context("failed to encode Terraform provider configuration")?;

    Ok(configure_provider::Request {
        terraform_version: TF_VERSION.to_owned(),
        config: Some(config),
        client_capabilities: Some(ClientCapabilities::default()),
    })
}

/// Starts the provider executable and prepares its standard output for handshake.
pub(super) fn spawn_provider_process(
    installation: &TerraformProviderInstallation,
) -> Result<(ChildGuard, tokio::process::ChildStdout)> {
    let mut child = ChildGuard(Some(
        Command::new(&installation.executable)
            .envs(env::vars())
            .env(MAGIC_COOKIE_KEY, MAGIC_COOKIE_VALUE)
            .env("TF_PROVIDER_LOG", "INFO")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "failed to start Terraform provider `{}` at `{}`",
                    installation.address,
                    installation.executable.display()
                )
            })?,
    ));

    debug!(
        checkpoint = "tfp.lifecycle.02.process_spawned",
        provider = %installation.address,
        version = %installation.version,
        executable = %installation.executable.display(),
        pid = ?child.id(),
        "Terraform provider lifecycle checkpoint"
    );

    // Drain stderr in the background so the child cannot block on a full pipe.
    let stderr = child
        .stderr
        .take()
        .context("Terraform provider process did not expose stderr")?;

    let provider_address = installation.address.clone();

    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();

        loop {
            line.clear();

            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    debug!(
                        checkpoint = "tfp.lifecycle.03.stderr",
                        provider = %provider_address,
                        stderr = %line.trim_end(),
                        "Terraform provider stderr"
                    );
                }
                Err(error) => {
                    warn!(
                        provider = %provider_address,
                        %error,
                        "failed to read Terraform provider stderr"
                    );
                    break;
                }
            }
        }
    });

    let stdout = child
        .stdout
        .take()
        .context("Terraform provider process did not expose stdout for handshake")?;

    Ok((child, stdout))
}

/// Reads and parses the provider's startup handshake.
///
/// After reading the handshake line, the remaining stdout is drained in the
/// background because Terraform providers may continue writing to that pipe.
pub(super) async fn read_handshake(
    stdout: tokio::process::ChildStdout,
    installation: &TerraformProviderInstallation,
    pid: Option<u32>,
) -> Result<Handshake> {
    let mut reader = BufReader::new(stdout);
    let mut handshake_line = String::new();

    let read = tokio::time::timeout(STARTUP_TIMEOUT, reader.read_line(&mut handshake_line))
        .await
        .with_context(|| {
            format!(
                "Terraform provider `{}` did not complete its handshake within {} seconds",
                installation.address,
                STARTUP_TIMEOUT.as_secs()
            )
        })??;

    if read == 0 {
        bail!("Terraform provider exited before writing its handshake");
    }

    tokio::spawn(async move {
        if let Err(error) = io::copy(&mut reader, &mut io::sink()).await {
            debug!(%error, "failed to drain Terraform provider stdout");
        }
    });

    let handshake = Handshake::parse(&handshake_line)
        .context("Terraform provider returned an invalid handshake")?;

    debug!(
        checkpoint = "tfp.lifecycle.04.handshake_received",
        provider = %installation.address,
        version = %installation.version,
        executable = %installation.executable.display(),
        pid = ?pid,
        protocol_version = handshake.protocol_version,
        "Terraform provider lifecycle checkpoint"
    );

    debug!(
        provider = %installation.address,
        protocol_version = handshake.protocol_version,
        transport = %handshake.network,
        "Completed Terraform plugin handshake"
    );

    Ok(handshake)
}

/// Retrieves provider metadata and schema.
///
/// GetMetadata is optional in Terraform's protocol, so an unimplemented
/// response is treated as an empty metadata response.
pub(super) async fn fetch_metadata_and_schema(
    channel: &Channel,
    protocol_version: u32,
    address: &strata_core::manifest::ProviderAddress,
) -> Result<(
    GetMetadataResponse,
    get_provider_schema::Response,
    Vec<String>,
)> {
    let (metadata_result, schema_result) = tokio::join!(
        unary_rpc_with_timeout_async::<_, get_metadata::Response>(
            channel,
            protocol_version,
            "GetMetadata",
            "GetMetadata",
            get_metadata::Request {},
            STARTUP_TIMEOUT,
        ),
        async {
            if protocol_version == 5 {
                unary_rpc_with_timeout_async::<_, generated_v5::get_provider_schema::Response>(
                    channel,
                    protocol_version,
                    "GetSchema",
                    "GetProviderSchema",
                    generated_v5::get_provider_schema::Request {},
                    STARTUP_TIMEOUT,
                )
                .await
                .map(convert_v5_schema_response)
                .context("Terraform provider GetSchema RPC failed")
            } else {
                unary_rpc_with_timeout_async::<_, get_provider_schema::Response>(
                    channel,
                    protocol_version,
                    "GetSchema",
                    "GetProviderSchema",
                    get_provider_schema::Request {},
                    STARTUP_TIMEOUT,
                )
                .await
                .context("Terraform provider GetProviderSchema RPC failed")
            }
        }
    );

    let metadata = match metadata_result {
        Ok(metadata) => metadata,
        Err(error) if is_unimplemented_rpc(&error) => {
            debug!(
                provider = ?address,
                "Terraform provider does not implement optional GetMetadata RPC"
            );
            get_metadata::Response::default()
        }
        Err(error) => {
            return Err(error).context("Terraform provider GetMetadata RPC failed");
        }
    };

    let mut diagnostics = check_diagnostics("GetMetadata", &metadata.diagnostics)?;
    let schema_response = schema_result?;

    diagnostics.extend(check_diagnostics(
        "GetProviderSchema",
        &schema_response.diagnostics,
    )?);

    Ok((metadata, schema_response, diagnostics))
}

/// Opens the transport selected by the provider's handshake.
pub(super) async fn connect(handshake: &Handshake) -> Result<Channel> {
    match handshake.network.as_str() {
        "tcp" => {
            let endpoint = Endpoint::from_shared(format!("http://{}", handshake.address))
                .context("invalid TCP endpoint in Terraform provider handshake")?
                .connect_timeout(STARTUP_TIMEOUT);

            endpoint
                .connect()
                .await
                .context("gRPC TCP connection failed")
        }
        #[cfg(unix)]
        "unix" => {
            let path = PathBuf::from(&handshake.address);

            if !path.is_absolute() {
                bail!("Terraform provider Unix socket path must be absolute");
            }

            let endpoint =
                Endpoint::from_static("http://[::]:50051").connect_timeout(STARTUP_TIMEOUT);

            endpoint
                .connect_with_connector(service_fn(move |_| {
                    let path = path.clone();

                    async move {
                        tokio::net::UnixStream::connect(path)
                            .await
                            .map(TokioIo::new)
                    }
                }))
                .await
                .context("gRPC Unix socket connection failed")
        }
        #[cfg(not(unix))]
        "unix" => {
            bail!("Terraform provider Unix sockets are not supported on this platform");
        }
        network => bail!("unsupported Terraform provider network `{network}`"),
    }
}

/// Executes a gRPC request with a timeout.
pub(super) async fn unary_rpc_with_timeout_async<Request, Response>(
    channel: &Channel,
    protocol_version: u32,
    protocol_v5_method: &str,
    protocol_v6_method: &str,
    request: Request,
    timeout: Duration,
) -> Result<Response>
where
    Request: Message + Send + Sync + 'static,
    Response: Message + Default + Send + 'static,
{
    tokio::time::timeout(
        timeout,
        unary_rpc_async(
            channel,
            protocol_version,
            protocol_v5_method,
            protocol_v6_method,
            request,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Terraform provider RPC timed out after {timeout:?}"))?
}

/// Sends a single unary RPC using the selected Terraform protocol version.
pub(super) async fn unary_rpc_async<Request, Response>(
    channel: &Channel,
    protocol_version: u32,
    protocol_v5_method: &str,
    protocol_v6_method: &str,
    request: Request,
) -> Result<Response>
where
    Request: Message + Send + Sync + 'static,
    Response: Message + Default + Send + 'static,
{
    let method = if protocol_version == 5 {
        protocol_v5_method
    } else {
        protocol_v6_method
    };

    let path = format!("/tfplugin{protocol_version}.Provider/{method}")
        .parse::<PathAndQuery>()
        .context("invalid Terraform provider RPC path")?;

    let mut client = Grpc::new(channel.clone())
        .max_decoding_message_size(MAX_GRPC_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_GRPC_MESSAGE_SIZE);

    tracing::trace!(
        protocol_version,
        method,
        "Sending Terraform provider gRPC request"
    );

    client
        .ready()
        .await
        .map_err(|error| anyhow::anyhow!("Terraform provider gRPC client is not ready: {error}"))?;

    client
        .unary(
            tonic::Request::new(request),
            path,
            tonic_prost::ProstCodec::default(),
        )
        .await
        .map(tonic::Response::into_inner)
        .context("Terraform provider gRPC request failed")
}

/// Converts a protocol v5 provider schema response into the normalized v6 shape.
fn convert_v5_schema_response(
    response: generated_v5::get_provider_schema::Response,
) -> get_provider_schema::Response {
    get_provider_schema::Response {
        provider: response.provider.map(convert_v5_schema),
        resource_schemas: response
            .resource_schemas
            .into_iter()
            .map(|(name, schema)| (name, convert_v5_schema(schema)))
            .collect(),
        data_source_schemas: response
            .data_source_schemas
            .into_iter()
            .map(|(name, schema)| (name, convert_v5_schema(schema)))
            .collect(),
        diagnostics: response
            .diagnostics
            .into_iter()
            .map(convert_v5_diagnostic)
            .collect(),
        provider_meta: response.provider_meta.map(convert_v5_schema),
        ..Default::default()
    }
}

/// Converts a protocol v5 schema into the v6 schema representation.
fn convert_v5_schema(schema: generated_v5::Schema) -> crate::protocol::generated::Schema {
    crate::protocol::generated::Schema {
        version: schema.version,
        block: schema.block.map(convert_v5_block),
    }
}

/// Converts a protocol v5 block and its nested blocks.
fn convert_v5_block(
    block: generated_v5::schema::Block,
) -> crate::protocol::generated::schema::Block {
    use crate::protocol::generated;

    generated::schema::Block {
        version: block.version,
        attributes: block
            .attributes
            .into_iter()
            .map(|attribute| generated::schema::Attribute {
                name: attribute.name,
                r#type: attribute.r#type,
                nested_type: None,
                description: attribute.description,
                required: attribute.required,
                optional: attribute.optional,
                computed: attribute.computed,
                sensitive: attribute.sensitive,
                description_kind: attribute.description_kind,
                deprecated: attribute.deprecated,
                write_only: attribute.write_only,
                deprecation_message: attribute.deprecation_message,
            })
            .collect(),
        block_types: block
            .block_types
            .into_iter()
            .map(|nested| generated::schema::NestedBlock {
                type_name: nested.type_name,
                block: nested.block.map(convert_v5_block),
                nesting: nested.nesting,
                min_items: nested.min_items,
                max_items: nested.max_items,
            })
            .collect(),
        description: block.description,
        description_kind: block.description_kind,
        deprecated: block.deprecated,
        deprecation_message: block.deprecation_message,
        computed: false,
    }
}

/// Converts a protocol v5 diagnostic into the normalized v6 representation.
fn convert_v5_diagnostic(
    diagnostic: generated_v5::Diagnostic,
) -> crate::protocol::generated::Diagnostic {
    use crate::protocol::{generated, generated_v5};

    generated::Diagnostic {
        severity: diagnostic.severity,
        summary: diagnostic.summary,
        detail: diagnostic.detail,
        attribute: diagnostic
            .attribute
            .map(|attribute| generated::AttributePath {
                steps: attribute
                    .steps
                    .into_iter()
                    .map(|step| generated::attribute_path::Step {
                        selector: step.selector.map(|selector| match selector {
                            generated_v5::attribute_path::step::Selector::AttributeName(name) => {
                                generated::attribute_path::step::Selector::AttributeName(name)
                            }
                            generated_v5::attribute_path::step::Selector::ElementKeyString(key) => {
                                generated::attribute_path::step::Selector::ElementKeyString(key)
                            }
                            generated_v5::attribute_path::step::Selector::ElementKeyInt(key) => {
                                generated::attribute_path::step::Selector::ElementKeyInt(key)
                            }
                        }),
                    })
                    .collect(),
            }),
    }
}

/// Collects warning diagnostics and returns an error if any error diagnostics exist.
pub(super) fn check_diagnostics(
    method: &str,
    diagnostics: &[crate::protocol::generated::Diagnostic],
) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    for diagnostic in diagnostics {
        let severity =
            crate::protocol::generated::diagnostic::Severity::try_from(diagnostic.severity)
                .unwrap_or(crate::protocol::generated::diagnostic::Severity::Invalid);

        let detail = if diagnostic.detail.is_empty() {
            diagnostic.summary.clone()
        } else {
            format!("{}: {}", diagnostic.summary, diagnostic.detail)
        };

        let detail = diagnostic
            .attribute
            .as_ref()
            .map(|path| format!("{detail} at {}", format_attribute_path(path)))
            .unwrap_or(detail);

        debug!(
            rpc = method,
            severity = ?severity,
            has_detail = !diagnostic.detail.is_empty(),
            attribute_path = ?diagnostic.attribute.as_ref().map(format_attribute_path),
            "Terraform provider diagnostic (message redacted)"
        );

        match severity {
            crate::protocol::generated::diagnostic::Severity::Warning => {
                warn!(
                    rpc = method,
                    "Terraform provider returned a warning diagnostic"
                );
                warnings.push(detail);
            }
            crate::protocol::generated::diagnostic::Severity::Invalid
            | crate::protocol::generated::diagnostic::Severity::Error => {
                errors.push(detail);
            }
        }
    }

    if errors.is_empty() {
        Ok(warnings)
    } else {
        bail!(
            "Terraform provider {method} returned error diagnostics: {}",
            errors.join("; ")
        )
    }
}

/// Checks whether a failed RPC was rejected because the method is unimplemented.
pub(super) fn is_unimplemented_rpc(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<tonic::Status>()
        .is_some_and(|status| status.code() == tonic::Code::Unimplemented)
}

/// Formats a Terraform attribute path into a readable Strata-style path.
pub(super) fn format_attribute_path(path: &crate::protocol::generated::AttributePath) -> String {
    use crate::protocol::generated::attribute_path::step::Selector;

    let mut formatted = String::new();

    for step in &path.steps {
        match step.selector.as_ref() {
            Some(Selector::AttributeName(name)) => {
                if !formatted.is_empty() {
                    formatted.push('.');
                }
                formatted.push_str(name);
            }
            Some(Selector::ElementKeyString(key)) => {
                formatted.push('[');
                formatted.push_str(&format!("{key:?}"));
                formatted.push(']');
            }
            Some(Selector::ElementKeyInt(index)) => {
                formatted.push('[');
                formatted.push_str(&index.to_string());
                formatted.push(']');
            }
            None => formatted.push_str("[?]"),
        }
    }

    if formatted.is_empty() {
        "<root>".to_owned()
    } else {
        formatted
    }
}

/// Creates Strata state from a Terraform resource value.
///
/// Sensitive attribute names are derived from the translated provider schema.
pub(super) fn make_state_from_value(
    address: ResourceId,
    resource_type: ResourceType,
    value: Value,
    schema: &ProviderSchema,
) -> Result<ResourceState> {
    let Value::Object(attributes) = value else {
        bail!("Terraform provider returned resource state that is not an object");
    };

    let resource_schema = schema
        .resource_schemas
        .get(&resource_type.0)
        .with_context(|| {
            format!(
                "Terraform resource schema `{}` is unavailable",
                resource_type.0
            )
        })?;

    let sensitive_attributes = resource_schema
        .attributes
        .iter()
        .filter(|(_, attribute)| attribute.sensitive)
        .map(|(name, _)| name.clone())
        .collect();

    Ok(ResourceState {
        address,
        resource_type,
        attributes,
        create_before_destroy: false,
        provider: None,
        depends_on: Vec::new(),
        sensitive_attributes,
        provider_metadata: Default::default(),
    })
}

/// Stores Terraform's private state and schema version in provider metadata.
pub(super) fn terraform_metadata(
    private: Vec<u8>,
    schema_version: i64,
) -> std::collections::BTreeMap<String, Value> {
    let mut metadata = std::collections::BTreeMap::new();

    metadata.insert(
        TERRAFORM_STATE_KEY.to_owned(),
        serde_json::json!({
            "private": hex_encode(&private),
            "schema_version": schema_version,
        }),
    );

    metadata
}

/// Retrieves Terraform's private state from Strata provider metadata.
pub(super) fn terraform_private(
    metadata: &std::collections::BTreeMap<String, Value>,
) -> Result<Vec<u8>> {
    let Some(value) = metadata.get(TERRAFORM_STATE_KEY) else {
        return Ok(Vec::new());
    };

    let encoded = value
        .get("private")
        .and_then(Value::as_str)
        .context("stored Terraform provider metadata has invalid private state")?;

    hex_decode(encoded).context("invalid hexadecimal Terraform private state")
}

/// Terminates a provider process and waits briefly for it to exit.
pub(super) async fn terminate_child(child: &mut Child) {
    if let Err(error) = child.start_kill() {
        debug!(%error, "could not terminate Terraform provider process");
    }

    match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            debug!(%error, "could not wait for Terraform provider process");
        }
        Err(_) => {
            debug!("timed out waiting for Terraform provider process to exit");
        }
    }
}

/// Waits for a provider process to exit, force-killing it after the shutdown deadline.
pub(super) async fn stop_child(child: &mut Child) -> Result<()> {
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;

    loop {
        if child
            .try_wait()
            .context("failed to check Terraform provider process status")?
            .is_some()
        {
            return Ok(());
        }

        if Instant::now() >= deadline {
            child
                .start_kill()
                .context("failed to terminate Terraform provider process")?;

            tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait())
                .await
                .context("timed out waiting for Terraform provider process to exit")?
                .context("failed to wait for Terraform provider process")?;

            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Controls how missing values are filled when completing a schema block.
#[derive(Clone, Copy)]
enum BlockCompletionMode {
    /// Resource values need null placeholders for all declared attributes.
    ResourceValue,

    /// Provider configuration only needs top-level attributes completed.
    ProviderConfig,
}

/// Fills omitted resource attributes and nested blocks using the provider schema.
pub(super) fn complete_resource_value(
    attributes: &Map<String, Value>,
    resource_schema: Option<&crate::protocol::generated::Schema>,
) -> Value {
    let mut proposed = attributes.clone();

    if let Some(block) = resource_schema.and_then(|schema| schema.block.as_ref()) {
        complete_block(&mut proposed, block, BlockCompletionMode::ResourceValue);
    }

    Value::Object(proposed)
}

/// Adds null values for attributes omitted from a resource block.
fn complete_attributes_value(
    values: &mut Map<String, Value>,
    attributes: &[crate::protocol::generated::schema::Attribute],
) {
    for attribute in attributes {
        let Some(value) = values.get_mut(&attribute.name) else {
            values.insert(attribute.name.clone(), Value::Null);
            continue;
        };

        if let (Some(nested_type), Value::Object(object)) = (&attribute.nested_type, value) {
            complete_attributes_value(object, &nested_type.attributes);
        }
    }
}

/// Completes provider configuration using the provider's declared schema.
pub(super) fn complete_provider_config(
    config: &Value,
    provider_schema: Option<&crate::protocol::generated::Schema>,
) -> Result<Value> {
    let Some(schema) = provider_schema else {
        return Ok(config.clone());
    };

    let Value::Object(config) = config else {
        bail!("Terraform provider configuration must be an object");
    };

    let mut config = config.clone();

    if let Some(block) = &schema.block {
        complete_block(&mut config, block, BlockCompletionMode::ProviderConfig);
    }

    Ok(Value::Object(config))
}

/// Recursively fills attributes and nested blocks according to their nesting mode.
fn complete_block(
    values: &mut Map<String, Value>,
    block: &crate::protocol::generated::schema::Block,
    mode_kind: BlockCompletionMode,
) {
    match mode_kind {
        BlockCompletionMode::ResourceValue => {
            complete_attributes_value(values, &block.attributes);
        }
        BlockCompletionMode::ProviderConfig => {
            for attribute in &block.attributes {
                values.entry(attribute.name.clone()).or_insert(Value::Null);
            }
        }
    }

    for nested in &block.block_types {
        let mode =
            crate::protocol::generated::schema::nested_block::NestingMode::try_from(nested.nesting)
                .unwrap_or(crate::protocol::generated::schema::nested_block::NestingMode::Invalid);

        let value = values
            .entry(nested.type_name.clone())
            .or_insert_with(|| match mode {
                crate::protocol::generated::schema::nested_block::NestingMode::List
                | crate::protocol::generated::schema::nested_block::NestingMode::Set => {
                    Value::Array(Vec::new())
                }
                crate::protocol::generated::schema::nested_block::NestingMode::Map => {
                    Value::Object(Map::new())
                }
                crate::protocol::generated::schema::nested_block::NestingMode::Group => {
                    let mut object = Map::new();

                    if let Some(block) = &nested.block {
                        complete_block(&mut object, block, mode_kind);
                    }

                    Value::Object(object)
                }
                _ => Value::Null,
            });

        let Some(nested_schema) = nested.block.as_ref() else {
            continue;
        };

        match (mode, value) {
            (
                crate::protocol::generated::schema::nested_block::NestingMode::Single
                | crate::protocol::generated::schema::nested_block::NestingMode::Group,
                Value::Object(object),
            ) => complete_block(object, nested_schema, mode_kind),

            (
                crate::protocol::generated::schema::nested_block::NestingMode::List
                | crate::protocol::generated::schema::nested_block::NestingMode::Set,
                Value::Array(items),
            ) => {
                for item in items {
                    if let Value::Object(object) = item {
                        complete_block(object, nested_schema, mode_kind);
                    }
                }
            }

            (
                crate::protocol::generated::schema::nested_block::NestingMode::Map,
                Value::Object(items),
            ) => {
                for item in items.values_mut() {
                    if let Value::Object(object) = item {
                        complete_block(object, nested_schema, mode_kind);
                    }
                }
            }

            _ => {}
        }
    }
}

/// Checks whether a provider configuration is effectively empty.
fn config_is_empty(value: &Value) -> bool {
    matches!(value, Value::Null) || matches!(value, Value::Object(map) if map.is_empty())
}

/// Describes the structure of a configuration without exposing its values.
///
/// This is useful for diagnostics and tracing without leaking credentials.
fn describe_config(value: &Value) -> String {
    fn describe(value: &Value) -> serde_json::Value {
        match value {
            Value::Object(map) => {
                let fields = map
                    .iter()
                    .map(|(key, value)| (key.clone(), describe(value)))
                    .collect::<serde_json::Map<_, _>>();

                serde_json::json!({
                    "type": "object",
                    "fields": fields
                })
            }
            Value::Array(values) => serde_json::json!({
                "type": "array",
                "length": values.len(),
                "items": values.first().map(describe)
            }),
            Value::String(_) => serde_json::json!({
                "type": "string",
                "redacted": true
            }),
            Value::Number(_) => serde_json::json!({
                "type": "number",
                "redacted": true
            }),
            Value::Bool(_) => serde_json::json!({
                "type": "boolean",
                "redacted": true
            }),
            Value::Null => serde_json::json!({
                "type": "null"
            }),
        }
    }

    describe(value).to_string()
}

/// Upgrades a resource's prior state when its stored schema version is outdated.
///
/// This stays here as a shared protocol helper; the provider-facing method
/// that decides when to call it remains on TerraformProvider.
pub(super) async fn upgrade_state(
    channel: &Channel,
    protocol_version: u32,
    type_name: &str,
    prior_version: i64,
    current_version: i64,
    state: &ResourceState,
    diagnostics: &mut Vec<String>,
) -> Result<Value> {
    let value = Value::Object(state.attributes.clone());

    if prior_version == current_version {
        return Ok(value);
    }

    let raw_state = serde_json::to_vec(&value)
        .context("failed to serialize prior Terraform state for schema upgrade")?;

    let response = unary_rpc_async::<_, upgrade_resource_state::Response>(
        channel,
        protocol_version,
        "UpgradeResourceState",
        "UpgradeResourceState",
        upgrade_resource_state::Request {
            type_name: type_name.to_owned(),
            version: prior_version,
            raw_state: Some(RawState {
                json: raw_state,
                flatmap: Default::default(),
            }),
        },
    )
    .await
    .context("Terraform provider UpgradeResourceState RPC failed")?;

    diagnostics.extend(check_diagnostics(
        "UpgradeResourceState",
        &response.diagnostics,
    )?);

    let upgraded = response
        .upgraded_state
        .as_ref()
        .context("Terraform provider UpgradeResourceState returned no upgraded state")?;

    decode_dynamic(upgraded).context("failed to decode upgraded Terraform resource state")
}

/// Converts a protocol v5 schema response's diagnostics and schema into v6 types.
///
/// Kept public within the parent module for the startup schema-fetch path.
pub(super) fn _schema_conversion_anchor(_: &ProviderSchema) {}

/// Converts protocol v5 diagnostics into the shared protocol representation.
///
/// Protocol v5 does not include the attribute path field available in v6.
pub fn normalize_v5_diagnostics(diagnostics: Vec<generated_v5::Diagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .map(|diagnostic| Diagnostic {
            severity: diagnostic.severity,
            summary: diagnostic.summary,
            detail: diagnostic.detail,
            attribute: None,
        })
        .collect()
}
