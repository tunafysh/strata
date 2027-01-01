use std::{future::Future, pin::Pin};

use anyhow::{Result, bail};
use strata_core::resource::{
    DataSourceDefinition, OperationInput, OperationOutput, ResourceDefinition, ResourceOperation,
    ResourceState,
};
use strata_provider_runtime::ProviderInstance;
use strata_provider_terraform::ProviderInstance as TerraformProviderInstance;

use crate::redaction::{
    redact_sensitive_values, sensitive_values_from_attributes, sensitive_values_from_input,
};

pub trait ProviderOperations: Send {
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>>;

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn read_data_source<'a>(
        &'a mut self,
        definition: DataSourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move {
            bail!(
                "provider does not support data sources ({})",
                definition.definition.resource_type.0
            )
        })
    }

    fn requires_replacement<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        let _ = (current, desired);
        Box::pin(async { Ok(false) })
    }

    fn replacement_attributes<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'a>> {
        Box::pin(async move {
            if self.requires_replacement(current, desired).await? {
                Ok(vec!["<provider>".to_owned()])
            } else {
                Ok(Vec::new())
            }
        })
    }

    fn shutdown(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

fn drain_terraform_diagnostics(
    provider: &mut TerraformProviderInstance,
    sensitive_values: &[String],
) {
    for diagnostic in provider.take_diagnostics() {
        let diagnostic = redact_sensitive_values(&diagnostic, sensitive_values);
        tracing::warn!(
            provider = %provider.installation().address,
            diagnostic = %diagnostic,
            "Terraform provider warning"
        );
    }
}

impl ProviderOperations for ProviderInstance {
    fn read_data_source<'a>(
        &'a mut self,
        definition: DataSourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move { ProviderInstance::read_data_source(self, definition).await })
    }
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>> {
        Box::pin(async move { ProviderInstance::execute(self, operation, input).await })
    }

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.configure(&serde_json::to_string(&config)?).await })
    }
}

impl ProviderOperations for TerraformProviderInstance {
    fn read_data_source<'a>(
        &'a mut self,
        definition: DataSourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_attributes(
                &definition.definition.attributes,
                &definition.definition.sensitive_attributes,
            );
            let result = TerraformProviderInstance::read_data_source(self, &definition).await;
            drain_terraform_diagnostics(self, &sensitive_values);
            result
        })
    }
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_input(&input);
            let result = TerraformProviderInstance::execute(self, operation, input).await;
            drain_terraform_diagnostics(self, &sensitive_values);
            result
        })
    }

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.configure_async(&config).await })
    }

    fn requires_replacement<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_input(&OperationInput::Update {
                current: current.clone(),
                desired: desired.clone(),
            });
            let result =
                TerraformProviderInstance::requires_replacement(self, &current, &desired).await;
            drain_terraform_diagnostics(self, &sensitive_values);
            result
        })
    }

    fn replacement_attributes<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_input(&OperationInput::Update {
                current: current.clone(),
                desired: desired.clone(),
            });
            let result =
                TerraformProviderInstance::replacement_attributes(self, &current, &desired).await;
            drain_terraform_diagnostics(self, &sensitive_values);
            result
        })
    }

    fn shutdown(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(TerraformProviderInstance::shutdown(self))
    }
}
