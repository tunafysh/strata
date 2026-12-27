use std::env;
use std::ops::{Deref, DerefMut};
use std::{collections::BTreeSet, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use hyper_util::rt::TokioIo;
use prost::Message;
use serde_json::{Map, Value};
use strata_core::{
    resource::{
        OperationInput, OperationOutput, ResourceAttributes, ResourceDefinition, ResourceId,
        ResourceOperation, ResourceState, ResourceType,
    },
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
use tracing::{debug, info, warn};

use crate::{
    discovery::TerraformProviderInstallation,
    protocol::{
        generated::{
            ClientCapabilities, RawState, apply_resource_change, configure_provider, get_metadata,
            get_metadata::Response as GetMetadataResponse, get_provider_schema,
            import_resource_state, plan_resource_change, read_data_source, read_resource,
            upgrade_resource_state,
        },
        handshake::{Handshake, MAGIC_COOKIE_KEY, MAGIC_COOKIE_VALUE},
    },
    schema::translate_provider_schema,
    value::{decode_dynamic, encode_dynamic, encode_dynamic_msgpack, hex_decode, hex_encode},
};

pub enum ProtocolVersion {
    V5,
    V6,
}

fn to_v5_dynamic(
    value: crate::protocol::generated::DynamicValue,
) -> crate::protocol::generated_v5::DynamicValue {
    crate::protocol::generated_v5::DynamicValue {
        json: value.json,
        msgpack: value.msgpack,
    }
}

fn from_v5_dynamic(
    value: crate::protocol::generated_v5::DynamicValue,
) -> crate::protocol::generated::DynamicValue {
    crate::protocol::generated::DynamicValue {
        json: value.json,
        msgpack: value.msgpack,
    }
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const TERRAFORM_STATE_KEY: &str = "terraform";
const MAX_GRPC_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
const TF_VERSION: &str = "1.13.2";

struct PlannedResourceChange {
    response: plan_resource_change::Response,
    prior_state: crate::protocol::generated::DynamicValue,
    config: crate::protocol::generated::DynamicValue,
}

/// Running Terraform plugin process connected over gRPC (protocol v5 or v6).
pub struct TerraformProvider {
    installation: TerraformProviderInstallation,
    child: Option<Child>,
    channel: Channel,
    protocol_version: u32,
    schema: ProviderSchema,
    raw_provider_schema: Option<crate::protocol::generated::Schema>,
    raw_resource_schemas: std::collections::HashMap<String, crate::protocol::generated::Schema>,
    metadata: GetMetadataResponse,
    diagnostics: Vec<String>,
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn release(&mut self) -> Child {
        self.0.take().expect("child process guard is armed")
    }
}

impl Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("child process guard is armed")
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("child process guard is armed")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut()
            && let Err(error) = child.start_kill()
        {
            debug!(%error, "could not terminate Terraform provider process");
        }
    }
}

impl TerraformProvider {
    /// Launches the provider binary and configures it with an empty JSON object.
    pub async fn launch(installation: TerraformProviderInstallation) -> Result<Self> {
        Self::launch_with_config(installation, Value::Object(Map::new())).await
    }

    /// Launches the provider binary and immediately sends `ConfigureProvider` with `provider_config`.
    pub async fn launch_with_config(
        installation: TerraformProviderInstallation,
        provider_config: Value,
    ) -> Result<Self> {
        let mut provider = Self::launch_unconfigured(installation).await?;
        provider.configure_async(&provider_config).await?;
        Ok(provider)
    }

    #[tracing::instrument(
        level = "debug",
        skip(installation),
        fields(provider = %installation.address, version = %installation.version)
    )]
    pub async fn launch_unconfigured(installation: TerraformProviderInstallation) -> Result<Self> {
        debug!(checkpoint = "tfp.lifecycle.01.executable_discovered", provider = %installation.address, version = %installation.version, executable = %installation.executable.display(), "Terraform provider lifecycle checkpoint");
        let (mut child, stdout) = spawn_provider_process(&installation)?;
        let handshake = read_handshake(stdout, &installation, child.id()).await?;

        let channel = tokio::time::timeout(STARTUP_TIMEOUT, connect(&handshake))
            .await
            .context("Terraform provider gRPC connection timed out")?
            .with_context(|| {
                format!(
                    "failed to connect to Terraform provider `{}` at {}://{}",
                    installation.address, handshake.network, handshake.address
                )
            })?;
        debug!(checkpoint = "tfp.lifecycle.05.transport_connected", provider = %installation.address, pid = ?child.id(), protocol_version = handshake.protocol_version, "Terraform provider lifecycle checkpoint");
        let (metadata, schema_response, diagnostics) =
            fetch_metadata_and_schema(&channel, handshake.protocol_version, &installation.address)
                .await?;
        let schema = translate_provider_schema(&schema_response)
            .context("failed to translate Terraform provider schema")?;
        debug!(checkpoint = "tfp.lifecycle.06.schema_loaded", provider = %installation.address, pid = ?child.id(), protocol_version = handshake.protocol_version, operation = "GetProviderSchema", "Terraform provider lifecycle checkpoint");
        let raw_provider_schema = schema_response.provider.clone();
        let raw_resource_schemas = schema_response.resource_schemas;
        Ok(Self {
            installation,
            child: Some(child.release()),
            channel,
            protocol_version: handshake.protocol_version,
            schema,
            raw_provider_schema,
            raw_resource_schemas,
            metadata,
            diagnostics,
        })
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, provider_config),
        fields(provider = %self.installation.address, protocol_version = self.protocol_version)
    )]
    pub async fn configure(&mut self, provider_config: &Value) -> Result<()> {
        self.configure_async(provider_config).await
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, provider_config),
        fields(provider = %self.installation.address, protocol_version = self.protocol_version)
    )]
    pub async fn configure_async(&mut self, provider_config: &Value) -> Result<()> {
        debug!(checkpoint = "tfp.lifecycle.07.configure_started", provider = %self.installation.address, version = %self.installation.version, executable = %self.installation.executable.display(), pid = ?self.child.as_ref().and_then(Child::id), protocol_version = self.protocol_version, operation = "ConfigureProvider", "Terraform provider lifecycle checkpoint");
        let request = build_configure_request(provider_config, self.raw_provider_schema.as_ref())?;
        let configured = unary_rpc_with_timeout_async::<_, configure_provider::Response>(
            &self.channel,
            self.protocol_version,
            "Configure",
            "ConfigureProvider",
            request,
            STARTUP_TIMEOUT,
        )
        .await
        .context("Terraform provider ConfigureProvider RPC failed")?;
        debug!(checkpoint = "tfp.lifecycle.08.configure_response", provider = %self.installation.address, pid = ?self.child.as_ref().and_then(Child::id), protocol_version = self.protocol_version, operation = "ConfigureProvider", diagnostic_count = configured.diagnostics.len(), "Terraform provider lifecycle checkpoint");
        self.record_configure_response(&configured)
    }

    fn record_configure_response(
        &mut self,
        configured: &configure_provider::Response,
    ) -> Result<()> {
        for diagnostic in &configured.diagnostics {
            let severity =
                crate::protocol::generated::diagnostic::Severity::try_from(diagnostic.severity)
                    .unwrap_or(crate::protocol::generated::diagnostic::Severity::Invalid);
            let attribute = diagnostic.attribute.as_ref().map(format_attribute_path);
            debug!(
                rpc = "ConfigureProvider",
                severity = ?severity,
                has_detail = !diagnostic.detail.is_empty(),
                attribute_path = ?attribute,
                "Terraform provider diagnostic (message redacted)"
            );
        }
        self.diagnostics.extend(check_diagnostics(
            "ConfigureProvider",
            &configured.diagnostics,
        )?);
        Ok(())
    }

    /// Returns the installation metadata for this running provider.
    pub fn installation(&self) -> &TerraformProviderInstallation {
        &self.installation
    }

    /// Returns the translated Strata [`ProviderSchema`] fetched at startup.
    pub fn schema(&self) -> &ProviderSchema {
        &self.schema
    }

    /// Returns the Terraform `GetMetadata` response (empty defaults when v5 providers omit it).
    pub fn metadata(&self) -> &GetMetadataResponse {
        &self.metadata
    }

    /// Drains and returns accumulated warning diagnostic messages from prior RPCs.
    pub fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.diagnostics)
    }

    /// Plans and applies a `Create`, `Update`, or `Delete` resource change over gRPC.
    #[tracing::instrument(
        level = "debug",
        skip(self, input),
        fields(provider = %self.installation.address, ?operation)
    )]
    pub async fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        match (operation, input) {
            (ResourceOperation::Create, OperationInput::Create { definition }) => {
                let planned = self.plan_change(None, &definition, false).await?;

                let state = self
                    .apply_change(&definition, planned, false)
                    .await?
                    .context("Terraform provider returned no state after resource creation")?;

                Ok(OperationOutput::Create(state))
            }
            (ResourceOperation::Update, OperationInput::Update { current, desired }) => {
                let planned = self.plan_change(Some(&current), &desired, false).await?;

                if !planned.response.requires_replace.is_empty() {
                    bail!(
                        "Terraform provider requires replacement of resource `{}`",
                        desired.address.0
                    );
                }

                let state = self
                    .apply_change(&desired, planned, false)
                    .await?
                    .context("Terraform provider returned no state after resource update")?;

                Ok(OperationOutput::Update(state))
            }
            (ResourceOperation::Delete, OperationInput::Delete { state }) => {
                let definition = ResourceDefinition {
                    address: state.address.clone(),
                    resource_type: state.resource_type.clone(),
                    attributes: ResourceAttributes::new(),
                    attribute_references: Vec::new(),
                    create_before_destroy: false,
                    recreate: false,
                    depends_on: Vec::new(),
                    sensitive_attributes: state.sensitive_attributes.clone(),
                };

                let planned = self.plan_change(Some(&state), &definition, true).await?;

                self.apply_change(&definition, planned, true).await?;

                Ok(OperationOutput::Delete)
            }
            (ResourceOperation::Read, _) => {
                bail!("ReadResource is available through read_resource, not apply execution")
            }
            (operation, input) => bail!(
                "Terraform provider operation `{operation:?}` does not match input `{input:?}`"
            ),
        }
    }

    /// Invokes `PlanResourceChange` to check whether transitioning `current` to `desired` forces replacement.
    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.address.0,
            resource_type = %desired.resource_type.0
        )
    )]
    pub async fn requires_replacement(
        &mut self,
        current: &ResourceState,
        desired: &ResourceDefinition,
    ) -> Result<bool> {
        Ok(!self
            .replacement_attributes(current, desired)
            .await?
            .is_empty())
    }

    /// Returns Terraform's exact replacement attribute paths from `PlanResourceChange`.
    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.address.0,
            resource_type = %desired.resource_type.0
        )
    )]
    pub async fn replacement_attributes(
        &mut self,
        current: &ResourceState,
        desired: &ResourceDefinition,
    ) -> Result<Vec<String>> {
        let planned = self.plan_change(Some(current), desired, false).await?;
        if planned.response.deferred.is_some() {
            bail!("Terraform provider deferred PlanResourceChange, which Strata cannot handle");
        }
        Ok(planned
            .response
            .requires_replace
            .iter()
            .map(format_attribute_path)
            .collect())
    }

    /// Refreshes live state for `current` via `ReadResource`, upgrading prior schema versions if needed.
    #[tracing::instrument(
        level = "debug",
        skip(self, current),
        fields(
            provider = %self.installation.address,
            resource_id = %current.address.0,
            resource_type = %current.resource_type.0
        )
    )]
    pub async fn read_resource(
        &mut self,
        current: &ResourceState,
    ) -> Result<Option<ResourceState>> {
        let type_name = current.resource_type.0.as_str();
        let schema_version = self.schema_version(type_name)?;
        let private = terraform_private(&current.provider_metadata)?;
        let current_state = self.upgrade_current_state(current).await?;
        let response = unary_rpc_async::<_, read_resource::Response>(
            &self.channel,
            self.protocol_version,
            "ReadResource",
            "ReadResource",
            read_resource::Request {
                type_name: type_name.to_owned(),
                current_state: Some(encode_dynamic(&current_state)?),
                private,
                provider_meta: Some(encode_dynamic(&Value::Null)?),
                client_capabilities: Some(ClientCapabilities::default()),
                current_identity: None,
            },
        )
        .await
        .context("Terraform provider ReadResource RPC failed")?;
        self.diagnostics
            .extend(check_diagnostics("ReadResource", &response.diagnostics)?);

        let Some(value) = response.new_state.as_ref() else {
            bail!("Terraform provider ReadResource returned no new state");
        };
        let decoded =
            decode_dynamic(value).context("failed to decode Terraform ReadResource state")?;
        if decoded.is_null() {
            return Ok(None);
        }
        let mut state = make_state_from_value(
            current.address.clone(),
            current.resource_type.clone(),
            decoded,
            &self.schema,
        )?;
        state.provider_metadata = terraform_metadata(response.private, schema_version);
        Ok(Some(state))
    }

    /// Executes Terraform's dedicated `ReadDataSource` query RPC.
    #[tracing::instrument(level = "debug", skip(self, definition), fields(provider = %self.installation.address, resource_type = %definition.resource_type.0))]
    pub async fn read_data_source(
        &mut self,
        definition: &ResourceDefinition,
    ) -> Result<ResourceState> {
        let (state, diagnostics) = self.read_data_source_raw(definition).await?;
        self.diagnostics
            .extend(check_diagnostics("ReadDataSource", &diagnostics)?);
        let state = state
            .as_ref()
            .context("Terraform provider ReadDataSource returned no state")?;
        let attributes =
            decode_dynamic(state).context("failed to decode Terraform ReadDataSource state")?;
        let attributes = attributes
            .as_object()
            .cloned()
            .context("Terraform ReadDataSource returned a non-object state")?;
        Ok(ResourceState {
            address: definition.address.clone(),
            resource_type: definition.resource_type.clone(),
            attributes,
            create_before_destroy: definition.create_before_destroy,
            provider: Some(self.installation.address.to_string()),
            depends_on: definition.depends_on.clone(),
            sensitive_attributes: definition.sensitive_attributes.clone(),
            provider_metadata: Default::default(),
        })
    }

    async fn read_data_source_raw(
        &self,
        definition: &ResourceDefinition,
    ) -> Result<(
        Option<crate::protocol::generated::DynamicValue>,
        Vec<crate::protocol::generated::Diagnostic>,
    )> {
        if self.protocol_version == 5 {
            use crate::protocol::generated_v5 as v5;
            let response = unary_rpc_async::<_, v5::read_data_source::Response>(
                &self.channel,
                5,
                "ReadDataSource",
                "ReadDataSource",
                v5::read_data_source::Request {
                    type_name: definition.resource_type.0.clone(),
                    config: Some(to_v5_dynamic(encode_dynamic(&Value::Object(
                        definition.attributes.clone(),
                    ))?)),
                    provider_meta: Some(to_v5_dynamic(encode_dynamic(&Value::Null)?)),
                    client_capabilities: Some(v5::ClientCapabilities::default()),
                },
            )
            .await
            .context("Terraform provider ReadDataSource RPC failed")?;
            let diagnostics = response
                .diagnostics
                .into_iter()
                .map(|d| crate::protocol::generated::Diagnostic {
                    severity: d.severity,
                    summary: d.summary,
                    detail: d.detail,
                    attribute: None,
                })
                .collect::<Vec<_>>();
            Ok((response.state.map(from_v5_dynamic), diagnostics))
        } else {
            let response = unary_rpc_async::<_, read_data_source::Response>(
                &self.channel,
                self.protocol_version,
                "ReadDataSource",
                "ReadDataSource",
                read_data_source::Request {
                    type_name: definition.resource_type.0.clone(),
                    config: Some(encode_dynamic(&Value::Object(
                        definition.attributes.clone(),
                    ))?),
                    provider_meta: Some(encode_dynamic(&Value::Null)?),
                    client_capabilities: Some(ClientCapabilities::default()),
                },
            )
            .await
            .context("Terraform provider ReadDataSource RPC failed")?;
            if response.deferred.is_some() {
                bail!("Terraform provider deferred ReadDataSource, which Strata cannot handle");
            }
            Ok((response.state, response.diagnostics))
        }
    }

    /// Imports an existing resource by provider-specific `id` via `ImportResourceState`.
    #[tracing::instrument(
        level = "debug",
        skip(self, id),
        fields(
            provider = %self.installation.address,
            resource_type = type_name,
            resource_id = address
        )
    )]
    pub async fn import_resource_state(
        &mut self,
        type_name: &str,
        id: &str,
        address: &str,
    ) -> Result<Vec<ResourceState>> {
        self.schema_version(type_name)?;
        let response = unary_rpc_async::<_, import_resource_state::Response>(
            &self.channel,
            self.protocol_version,
            "ImportResourceState",
            "ImportResourceState",
            import_resource_state::Request {
                type_name: type_name.to_owned(),
                id: id.to_owned(),
                client_capabilities: Some(ClientCapabilities::default()),
                identity: None,
            },
        )
        .await
        .context("Terraform provider ImportResourceState RPC failed")?;
        self.diagnostics.extend(check_diagnostics(
            "ImportResourceState",
            &response.diagnostics,
        )?);
        if response.deferred.is_some() {
            bail!("Terraform provider deferred ImportResourceState, which Strata cannot handle");
        }

        let imported_count = response.imported_resources.len();
        response
            .imported_resources
            .into_iter()
            .enumerate()
            .map(|(index, imported)| {
                let imported_type = if imported.type_name.is_empty() {
                    type_name
                } else {
                    imported.type_name.as_str()
                };
                let state_value = imported
                    .state
                    .as_ref()
                    .context("Terraform ImportResourceState returned an item without state")?;
                let address = if imported_count == 1 {
                    address.to_owned()
                } else {
                    format!("{address}[{index}]")
                };
                let mut state = make_state_from_value(
                    ResourceId(address),
                    ResourceType(imported_type.to_owned()),
                    decode_dynamic(state_value)
                        .context("failed to decode imported Terraform resource state")?,
                    &self.schema,
                )?;
                state.provider_metadata =
                    terraform_metadata(imported.private, self.schema_version(imported_type)?);
                Ok(state)
            })
            .collect()
    }

    /// Sends `StopProvider` and waits for the plugin child process to exit, force-killing on timeout.
    #[tracing::instrument(
        level = "debug",
        skip(self),
        fields(provider = %self.installation.address)
    )]
    pub async fn shutdown(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        info!(provider = %self.installation.address, "Stopping Terraform provider");
        let response = tokio::time::timeout(
            SHUTDOWN_TIMEOUT,
            unary_rpc_async::<_, crate::protocol::generated::stop_provider::Response>(
                &self.channel,
                self.protocol_version,
                "Stop",
                "StopProvider",
                crate::protocol::generated::stop_provider::Request {},
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Terraform provider StopProvider RPC timed out"))
        .and_then(|result| result.context("Terraform provider StopProvider RPC failed"));
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                terminate_child(&mut child).await;
                return Err(error);
            }
        };
        let process_result = stop_child(&mut child).await;
        if let Err(error) = process_result {
            terminate_child(&mut child).await;
            return Err(error);
        }
        if !response.error.is_empty() {
            bail!("Terraform provider StopProvider failed: {}", response.error);
        }
        Ok(())
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.address.0,
            resource_type = %desired.resource_type.0,
            deleting
        )
    )]
    async fn plan_change(
        &mut self,
        current: Option<&ResourceState>,
        desired: &ResourceDefinition,
        deleting: bool,
    ) -> Result<PlannedResourceChange> {
        let type_name = desired.resource_type.0.as_str();

        let prior_state = match current {
            Some(state) => encode_dynamic_msgpack(&self.upgrade_current_state(state).await?)?,
            None => encode_dynamic_msgpack(&Value::Null)?,
        };

        let proposed_state = if deleting {
            encode_dynamic_msgpack(&Value::Null)?
        } else {
            encode_dynamic_msgpack(&complete_resource_value(
                &desired.attributes,
                self.raw_resource_schemas.get(type_name),
            ))?
        };

        let config = if deleting {
            encode_dynamic_msgpack(&Value::Null)?
        } else {
            proposed_state.clone()
        };

        let provider_meta = encode_dynamic_msgpack(&Value::Null)?;
        let prior_private = current
            .map(|state| terraform_private(&state.provider_metadata))
            .transpose()?
            .unwrap_or_default();

        let response = unary_rpc_async::<_, plan_resource_change::Response>(
            &self.channel,
            self.protocol_version,
            "PlanResourceChange",
            "PlanResourceChange",
            plan_resource_change::Request {
                type_name: type_name.to_owned(),
                prior_state: Some(prior_state.clone()),
                proposed_new_state: Some(proposed_state),
                config: Some(config.clone()),
                prior_private,
                provider_meta: Some(provider_meta),
                client_capabilities: Some(ClientCapabilities::default()),
                prior_identity: None,
                planned_private: Vec::new(),
            },
        )
        .await
        .context("Terraform provider PlanResourceChange RPC failed")?;

        self.diagnostics.extend(check_diagnostics(
            "PlanResourceChange",
            &response.diagnostics,
        )?);

        if response.deferred.is_some() {
            bail!("Terraform provider deferred PlanResourceChange, which Strata cannot handle");
        }

        Ok(PlannedResourceChange {
            response,
            prior_state,
            config,
        })
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, desired, planned),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.address.0,
            resource_type = %desired.resource_type.0,
            deleting
        )
    )]
    async fn apply_change(
        &mut self,
        desired: &ResourceDefinition,
        planned: PlannedResourceChange,
        deleting: bool,
    ) -> Result<Option<ResourceState>> {
        let type_name = desired.resource_type.0.as_str();
        let schema_version = self.schema_version(type_name)?;

        let response = planned.response;

        let planned_state = response
            .planned_state
            .context("Terraform provider PlanResourceChange returned no planned state")?;

        let applied = unary_rpc_async::<_, apply_resource_change::Response>(
            &self.channel,
            self.protocol_version,
            "ApplyResourceChange",
            "ApplyResourceChange",
            apply_resource_change::Request {
                type_name: type_name.to_owned(),
                prior_state: Some(planned.prior_state),
                planned_state: Some(planned_state),
                config: Some(planned.config),
                planned_private: response.planned_private,
                provider_meta: Some(encode_dynamic(&Value::Null)?),
                planned_identity: response.planned_identity,
            },
        )
        .await
        .context("Terraform provider ApplyResourceChange RPC failed")?;

        self.diagnostics.extend(check_diagnostics(
            "ApplyResourceChange",
            &applied.diagnostics,
        )?);

        let state_value = applied
            .new_state
            .as_ref()
            .context("Terraform provider ApplyResourceChange returned no new state")?;

        let value = decode_dynamic(state_value)
            .context("failed to decode Terraform ApplyResourceChange state")?;

        if value.is_null() {
            if deleting {
                return Ok(None);
            }

            bail!("Terraform provider returned null state for a non-delete operation");
        }

        if deleting {
            bail!("Terraform provider returned non-null state for a delete operation");
        }

        let mut state = make_state_from_value(
            desired.address.clone(),
            desired.resource_type.clone(),
            value,
            &self.schema,
        )?;

        state.sensitive_attributes = desired.sensitive_attributes.clone();
        state.provider_metadata = terraform_metadata(applied.private, schema_version);

        Ok(Some(state))
    }

    fn schema_version(&self, type_name: &str) -> Result<i64> {
        self.raw_resource_schemas
            .get(type_name)
            .with_context(|| {
                format!(
                    "Terraform provider `{}` has no resource schema `{type_name}`",
                    self.installation.address
                )
            })
            .map(|schema| schema.version)
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, current),
        fields(
            provider = %self.installation.address,
            resource_id = %current.address.0,
            resource_type = %current.resource_type.0
        )
    )]
    async fn upgrade_current_state(&mut self, current: &ResourceState) -> Result<Value> {
        let type_name = current.resource_type.0.as_str();
        let current_version = self.schema_version(type_name)?;
        let prior_version = current
            .provider_metadata
            .get(TERRAFORM_STATE_KEY)
            .and_then(|metadata| metadata.get("schema_version"))
            .and_then(Value::as_i64)
            .unwrap_or(current_version);
        let state = Value::Object(current.attributes.clone());
        if prior_version == current_version {
            return Ok(state);
        }

        let raw_state = serde_json::to_vec(&state)
            .context("failed to serialize prior Terraform state for schema upgrade")?;
        let response = unary_rpc_async::<_, upgrade_resource_state::Response>(
            &self.channel,
            self.protocol_version,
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
        self.diagnostics.extend(check_diagnostics(
            "UpgradeResourceState",
            &response.diagnostics,
        )?);
        let upgraded = response
            .upgraded_state
            .as_ref()
            .context("Terraform provider UpgradeResourceState returned no upgraded state")?;
        decode_dynamic(upgraded).context("failed to decode upgraded Terraform resource state")
    }
}

fn build_configure_request(
    provider_config: &Value,
    provider_schema: Option<&crate::protocol::generated::Schema>,
) -> Result<configure_provider::Request> {
    debug!(rpc = "ConfigureProvider", config_empty = config_is_empty(provider_config), config_structure = %describe_config(provider_config), "encoding Terraform provider configuration (values redacted)");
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

fn spawn_provider_process(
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
    debug!(checkpoint = "tfp.lifecycle.02.process_spawned", provider = %installation.address, version = %installation.version, executable = %installation.executable.display(), pid = ?child.id(), "Terraform provider lifecycle checkpoint");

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
                    debug!(checkpoint = "tfp.lifecycle.03.stderr", provider = %provider_address, stderr = %line.trim_end(), "Terraform provider stderr")
                }
                Err(error) => {
                    warn!(provider = %provider_address, %error, "failed to read Terraform provider stderr");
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

async fn read_handshake(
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
    let handshake = match Handshake::parse(&handshake_line) {
        Ok(handshake) => handshake,
        Err(error) => {
            return Err(error).context("Terraform provider returned an invalid handshake");
        }
    };
    debug!(checkpoint = "tfp.lifecycle.04.handshake_received", provider = %installation.address, version = %installation.version, executable = %installation.executable.display(), pid = ?pid, protocol_version = handshake.protocol_version, "Terraform provider lifecycle checkpoint");
    debug!(
        provider = %installation.address,
        protocol_version = handshake.protocol_version,
        transport = %handshake.network,
        "Completed Terraform plugin handshake"
    );
    Ok(handshake)
}

async fn fetch_metadata_and_schema(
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
                unary_rpc_with_timeout_async::<
                    _,
                    crate::protocol::generated_v5::get_provider_schema::Response,
                >(
                    channel,
                    protocol_version,
                    "GetSchema",
                    "GetProviderSchema",
                    crate::protocol::generated_v5::get_provider_schema::Request {},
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
        Err(error) => return Err(error).context("Terraform provider GetMetadata RPC failed"),
    };
    let mut diagnostics = check_diagnostics("GetMetadata", &metadata.diagnostics)?;
    let schema_response = schema_result?;
    diagnostics.extend(check_diagnostics(
        "GetProviderSchema",
        &schema_response.diagnostics,
    )?);
    Ok((metadata, schema_response, diagnostics))
}

#[derive(Clone, Copy)]
enum BlockCompletionMode {
    ResourceValue,
    ProviderConfig,
}

fn complete_resource_value(
    attributes: &Map<String, Value>,
    resource_schema: Option<&crate::protocol::generated::Schema>,
) -> Value {
    let mut proposed = attributes.clone();
    if let Some(block) = resource_schema.and_then(|schema| schema.block.as_ref()) {
        complete_block(&mut proposed, block, BlockCompletionMode::ResourceValue);
    }
    Value::Object(proposed)
}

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

fn complete_provider_config(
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

fn config_is_empty(value: &Value) -> bool {
    matches!(value, Value::Null) || matches!(value, Value::Object(map) if map.is_empty())
}

fn describe_config(value: &Value) -> String {
    fn describe(value: &Value) -> serde_json::Value {
        match value {
            Value::Object(map) => {
                let fields = map
                    .iter()
                    .map(|(key, value)| (key.clone(), describe(value)))
                    .collect::<serde_json::Map<_, _>>();
                serde_json::json!({ "type": "object", "fields": fields })
            }
            Value::Array(values) => serde_json::json!({
                "type": "array",
                "length": values.len(),
                "items": values.first().map(describe)
            }),
            Value::String(_) => serde_json::json!({ "type": "string", "redacted": true }),
            Value::Number(_) => serde_json::json!({ "type": "number", "redacted": true }),
            Value::Bool(_) => serde_json::json!({ "type": "boolean", "redacted": true }),
            Value::Null => serde_json::json!({ "type": "null" }),
        }
    }
    describe(value).to_string()
}

async fn connect(handshake: &Handshake) -> Result<Channel> {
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
        "unix" => bail!("Terraform provider Unix sockets are not supported on this platform"),
        network => bail!("unsupported Terraform provider network `{network}`"),
    }
}

async fn unary_rpc_with_timeout_async<Request, Response>(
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

async fn unary_rpc_async<Request, Response>(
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
    let channel = channel.clone();

    tracing::trace!(
        protocol_version,
        method,
        "Sending Terraform provider gRPC request"
    );
    let mut client = Grpc::new(channel)
        .max_decoding_message_size(MAX_GRPC_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_GRPC_MESSAGE_SIZE);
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

fn convert_v5_schema_response(
    response: crate::protocol::generated_v5::get_provider_schema::Response,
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

fn convert_v5_schema(
    schema: crate::protocol::generated_v5::Schema,
) -> crate::protocol::generated::Schema {
    crate::protocol::generated::Schema {
        version: schema.version,
        block: schema.block.map(convert_v5_block),
    }
}

fn convert_v5_block(
    block: crate::protocol::generated_v5::schema::Block,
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

fn convert_v5_diagnostic(
    diagnostic: crate::protocol::generated_v5::Diagnostic,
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

fn check_diagnostics(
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
            .map(|path| format!("{} at {}", detail, format_attribute_path(path)))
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

fn is_unimplemented_rpc(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<tonic::Status>()
        .is_some_and(|status| status.code() == tonic::Code::Unimplemented)
}

fn format_attribute_path(path: &crate::protocol::generated::AttributePath) -> String {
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

fn make_state_from_value(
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
        .collect::<BTreeSet<_>>();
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

fn terraform_metadata(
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

fn terraform_private(metadata: &std::collections::BTreeMap<String, Value>) -> Result<Vec<u8>> {
    let Some(value) = metadata.get(TERRAFORM_STATE_KEY) else {
        return Ok(Vec::new());
    };
    let encoded = value
        .get("private")
        .and_then(Value::as_str)
        .context("stored Terraform provider metadata has invalid private state")?;
    hex_decode(encoded).context("invalid hexadecimal Terraform private state")
}

async fn terminate_child(child: &mut Child) {
    if let Err(error) = child.start_kill() {
        debug!(%error, "could not terminate Terraform provider process");
    }
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => debug!(%error, "could not wait for Terraform provider process"),
        Err(_) => debug!("timed out waiting for Terraform provider process to exit"),
    }
}

async fn stop_child(child: &mut Child) -> Result<()> {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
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
}
