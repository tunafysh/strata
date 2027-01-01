use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use strata_core::resource::{
    Definition, OperationInput, OperationOutput, ResourceAttributes, ResourceDefinition,
    ResourceState,
};

use crate::{
    instance::utils::{
        TERRAFORM_STATE_KEY, complete_resource_value, format_attribute_path, make_state_from_value,
        terraform_metadata, terraform_private, unary_rpc_async,
    },
    protocol::generated::{
        ClientCapabilities, DynamicValue, RawState, apply_resource_change, plan_resource_change,
        upgrade_resource_state,
    },
    value::{decode_dynamic, encode_dynamic_msgpack},
};

use super::*;

/// Holds the v6 planning result needed to apply a managed-resource change.
///
/// The original prior state and configuration are retained because Terraform
/// requires them to be sent back unchanged during ApplyResourceChange.
pub(super) struct PlannedResourceChange {
    response: plan_resource_change::Response,
    prior_state: DynamicValue,
    config: DynamicValue,
}

impl TerraformProvider {
    /// Rejects managed-resource operations when using the partial v5 adapter.
    ///
    /// The current v5 protocol implementation supports schema discovery and
    /// data-source reads, but its generated definitions do not include the
    /// managed-resource RPCs used by these operations.
    pub(super) fn ensure_managed_resource_protocol(&self, operation: &str) -> Result<()> {
        if self.protocol_version == 5 {
            bail!("Terraform protocol v5 does not support managed-resource {operation} in Strata");
        }

        Ok(())
    }

    /// Plans and applies a Create, Update, or Delete resource operation.
    ///
    /// Strata owns operation dispatch and lifecycle decisions, while Terraform
    /// owns the provider-specific resource diff and resulting state.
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
                let planned = self
                    .plan_change(None, &definition.definition, false)
                    .await?;

                let state = self
                    .apply_change(&definition, planned, false)
                    .await?
                    .ok_or_else(|| {
                        anyhow!("Terraform provider returned no state after resource creation")
                    })?;

                Ok(OperationOutput::Create(state))
            }

            (ResourceOperation::Update, OperationInput::Update { current, desired }) => {
                let planned = self
                    .plan_change(Some(&current), &desired.definition, false)
                    .await?;

                if !self.replacement_paths(&planned).is_empty() {
                    bail!(
                        "Terraform provider requires replacement of resource `{}`",
                        desired.definition.address.0
                    );
                }

                let state = self
                    .apply_change(&desired, planned, false)
                    .await?
                    .context("Terraform provider returned no state after resource update")?;

                Ok(OperationOutput::Update(state))
            }

            (ResourceOperation::Delete, OperationInput::Delete { state }) => {
                // Terraform needs a resource definition for its planning RPC.
                // An empty configuration represents deletion using prior state.
                let definition = ResourceDefinition {
                    definition: Definition {
                        address: state.address.clone(),
                        resource_type: state.resource_type.clone(),
                        attributes: ResourceAttributes::new(),
                        attribute_references: Vec::new(),
                        depends_on: state.depends_on.clone(),
                        sensitive_attributes: state.sensitive_attributes.clone(),
                    },
                    create_before_destroy: state.create_before_destroy,
                    recreate: false,
                };

                let planned = self
                    .plan_change(Some(&state), &definition.definition, true)
                    .await?;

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

    /// Checks whether Terraform requires replacing a resource.
    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.definition.address.0,
            resource_type = %desired.definition.resource_type.0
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

    /// Returns Terraform's exact replacement attribute paths.
    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.definition.address.0,
            resource_type = %desired.definition.resource_type.0
        )
    )]
    pub async fn replacement_attributes(
        &mut self,
        current: &ResourceState,
        desired: &ResourceDefinition,
    ) -> Result<Vec<String>> {
        let planned = self
            .plan_change(Some(current), &desired.definition, false)
            .await?;

        Ok(self.replacement_paths(&planned))
    }

    /// Extracts replacement paths from Terraform's planning response.
    fn replacement_paths(&self, planned: &PlannedResourceChange) -> Vec<String> {
        planned
            .response
            .requires_replace
            .iter()
            .map(format_attribute_path)
            .collect()
    }

    /// Invokes Terraform's v6 PlanResourceChange RPC.
    ///
    /// Managed-resource planning is deliberately v6-only in the current
    /// adapter. v5 schema and data-source support remain independent of this.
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
        desired: &Definition,
        deleting: bool,
    ) -> Result<PlannedResourceChange> {
        self.ensure_managed_resource_protocol("planning")?;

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

    /// Applies a previously planned managed-resource change.
    ///
    /// The planned state and private data are passed back unchanged so the
    /// provider applies exactly the change it previously planned.
    #[tracing::instrument(
        level = "debug",
        skip(self, desired, planned),
        fields(
            provider = %self.installation.address,
            resource_id = %desired.definition.address.0,
            resource_type = %desired.definition.resource_type.0,
            deleting
        )
    )]
    async fn apply_change(
        &mut self,
        desired: &ResourceDefinition,
        planned: PlannedResourceChange,
        deleting: bool,
    ) -> Result<Option<ResourceState>> {
        self.ensure_managed_resource_protocol("applying")?;

        let definition = &desired.definition;
        let type_name = definition.resource_type.0.as_str();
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
                provider_meta: Some(encode_dynamic_msgpack(&Value::Null)?),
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
            definition.address.clone(),
            definition.resource_type.clone(),
            value,
            &self.schema,
        )?;

        // Terraform owns the returned attributes. Strata retains its own
        // lifecycle, dependency, provider and sensitivity metadata.
        state.create_before_destroy = desired.create_before_destroy;
        state.provider = Some(self.installation.address.to_string());
        state.depends_on = definition.depends_on.clone();
        state.sensitive_attributes = definition.sensitive_attributes.clone();
        state.provider_metadata = terraform_metadata(applied.private, schema_version);

        Ok(Some(state))
    }

    /// Returns the installed schema version for a managed resource type.
    pub(super) fn schema_version(&self, type_name: &str) -> Result<i64> {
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

    /// Upgrades stored state when the Terraform provider schema version changes.
    ///
    /// Providers receive the original serialized state and version so they can
    /// migrate it to their currently installed resource schema.
    #[tracing::instrument(
        level = "debug",
        skip(self, current),
        fields(
            provider = %self.installation.address,
            resource_id = %current.address.0,
            resource_type = %current.resource_type.0
        )
    )]
    pub(super) async fn upgrade_current_state(&mut self, current: &ResourceState) -> Result<Value> {
        self.ensure_managed_resource_protocol("state upgrades")?;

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
