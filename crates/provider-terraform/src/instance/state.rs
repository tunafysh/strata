use anyhow::{Context, Result, bail};
use serde_json::Value;
use tracing::instrument;

use strata_core::resource::{
    DataSourceDefinition, Definition, ResourceId, ResourceState, ResourceType,
};

use crate::{
    instance::utils::{
        from_v5_dynamic, make_state_from_value, terraform_metadata, terraform_private,
        to_v5_dynamic, unary_rpc_async,
    },
    protocol::generated::{
        ClientCapabilities, Diagnostic, DynamicValue, import_resource_state, read_data_source,
        read_resource,
    },
    value::{decode_dynamic, encode_dynamic},
};

use super::{TerraformProvider, utils::check_diagnostics};

impl TerraformProvider {
    /// Refreshes a managed resource through Terraform's ReadResource RPC.
    ///
    /// The current state is upgraded before being sent to the provider so that
    /// Terraform receives a representation compatible with the installed schema.
    #[instrument(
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

        // Terraform represents a deleted remote resource with a null state.
        if decoded.is_null() {
            return Ok(None);
        }

        let mut state = make_state_from_value(
            current.address.clone(),
            current.resource_type.clone(),
            decoded,
            &self.schema,
        )?;

        // A refresh updates provider-owned attributes, not Strata's configuration
        // or lifecycle metadata.
        state.create_before_destroy = current.create_before_destroy;
        state.provider = current.provider.clone();
        state.depends_on = current.depends_on.clone();
        state.sensitive_attributes = current.sensitive_attributes.clone();
        state.provider_metadata = terraform_metadata(response.private, schema_version);

        Ok(Some(state))
    }

    /// Executes Terraform's dedicated ReadDataSource query RPC.
    ///
    /// Data sources are read directly from their configuration rather than
    /// refreshed from previously persisted managed-resource state.
    #[instrument(
        level = "debug",
        skip(self, definition),
        fields(
            provider = %self.installation.address,
            resource_type = %definition.definition.resource_type.0
        )
    )]
    pub async fn read_data_source(
        &mut self,
        definition: &DataSourceDefinition,
    ) -> Result<ResourceState> {
        let definition = &definition.definition;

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
            create_before_destroy: false,
            provider: Some(self.installation.address.to_string()),
            depends_on: definition.depends_on.clone(),
            sensitive_attributes: definition.sensitive_attributes.clone(),
            provider_metadata: Default::default(),
        })
    }

    /// Performs the protocol-specific ReadDataSource RPC.
    ///
    /// Protocol v5 uses a different dynamic-value representation and does not
    /// expose the deferred response field available in protocol v6.
    async fn read_data_source_raw(
        &self,
        definition: &Definition,
    ) -> Result<(Option<DynamicValue>, Vec<Diagnostic>)> {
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

            // Normalize v5 diagnostics into the shared protocol representation.
            let diagnostics = response
                .diagnostics
                .into_iter()
                .map(|diagnostic| Diagnostic {
                    severity: diagnostic.severity,
                    summary: diagnostic.summary,
                    detail: diagnostic.detail,
                    attribute: None,
                })
                .collect();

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

    /// Imports existing resources through Terraform's ImportResourceState RPC.
    ///
    /// Terraform may return multiple resources for a single import operation.
    /// Each returned resource receives a stable Strata address derived from
    /// the requested address and its position in the import response.
    #[instrument(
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

                let resource_address = if imported_count == 1 {
                    address.to_owned()
                } else {
                    format!("{address}[{index}]")
                };

                let mut state = make_state_from_value(
                    ResourceId(resource_address),
                    ResourceType(imported_type.to_owned()),
                    decode_dynamic(state_value)
                        .context("failed to decode imported Terraform resource state")?,
                    &self.schema,
                )?;

                state.provider = Some(self.installation.address.to_string());
                state.provider_metadata =
                    terraform_metadata(imported.private, self.schema_version(imported_type)?);

                Ok(state)
            })
            .collect()
    }
}
