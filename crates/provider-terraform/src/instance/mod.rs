mod operations;
mod state;
mod utils;

use std::ops::{Deref, DerefMut};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use strata_core::{resource::ResourceOperation, schema::ProviderSchema};
use tokio::process::Child;
use tonic::transport::Channel;
use tracing::{debug, info};

use crate::{
    discovery::TerraformProviderInstallation,
    protocol::generated::{configure_provider, get_metadata::Response as GetMetadataResponse},
    schema::translate_provider_schema,
};

use utils::{
    build_configure_request, check_diagnostics, connect, fetch_metadata_and_schema, read_handshake,
    spawn_provider_process, stop_child, terminate_child, unary_rpc_with_timeout_async,
};

/// Terraform CLI version advertised during provider configuration.
const TF_VERSION: &str = "1.13.2";

/// Maximum time allowed for provider startup and configuration.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum time allowed for graceful provider shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Running Terraform plugin process connected over gRPC.
///
/// The provider owns its child process and channel. Its schema and metadata
/// are fetched during startup and retained for subsequent operations.
pub struct TerraformProvider {
    pub(super) installation: TerraformProviderInstallation,
    pub(super) child: Option<Child>,
    pub(super) channel: Channel,
    pub(super) protocol_version: u32,
    pub(super) schema: ProviderSchema,
    pub(super) raw_provider_schema: Option<crate::protocol::generated::Schema>,
    pub(super) raw_resource_schemas:
        std::collections::HashMap<String, crate::protocol::generated::Schema>,
    pub(super) metadata: GetMetadataResponse,
    pub(super) diagnostics: Vec<String>,
}

/// Ensures a provider process is terminated if startup fails.
///
/// Once startup succeeds, `release` transfers ownership of the child process
/// to `TerraformProvider`.
pub(super) struct ChildGuard(Option<Child>);

impl ChildGuard {
    /// Disarms the guard and returns the child process.
    pub(super) fn release(&mut self) -> Child {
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

    /// Launches the provider binary and immediately configures it.
    pub async fn launch_with_config(
        installation: TerraformProviderInstallation,
        provider_config: Value,
    ) -> Result<Self> {
        let mut provider = Self::launch_unconfigured(installation).await?;
        provider.configure_async(&provider_config).await?;
        Ok(provider)
    }

    /// Launches the provider without sending ConfigureProvider.
    ///
    /// This performs the plugin handshake, establishes the gRPC connection,
    /// and retrieves the provider's schema and metadata.
    #[tracing::instrument(
        level = "debug",
        skip(installation),
        fields(
            provider = %installation.address,
            version = %installation.version
        )
    )]
    pub async fn launch_unconfigured(installation: TerraformProviderInstallation) -> Result<Self> {
        debug!(
            checkpoint = "tfp.lifecycle.01.executable_discovered",
            provider = %installation.address,
            version = %installation.version,
            executable = %installation.executable.display(),
            "Terraform provider lifecycle checkpoint"
        );

        // Keep the child guarded until every startup step succeeds.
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

        debug!(
            checkpoint = "tfp.lifecycle.05.transport_connected",
            provider = %installation.address,
            pid = ?child.id(),
            protocol_version = handshake.protocol_version,
            "Terraform provider lifecycle checkpoint"
        );

        let (metadata, schema_response, diagnostics) =
            fetch_metadata_and_schema(&channel, handshake.protocol_version, &installation.address)
                .await?;

        let schema = translate_provider_schema(&schema_response)
            .context("failed to translate Terraform provider schema")?;

        debug!(
            checkpoint = "tfp.lifecycle.06.schema_loaded",
            provider = %installation.address,
            pid = ?child.id(),
            protocol_version = handshake.protocol_version,
            operation = "GetProviderSchema",
            "Terraform provider lifecycle checkpoint"
        );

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

    /// Configures the provider using its current protocol connection.
    pub async fn configure(&mut self, provider_config: &Value) -> Result<()> {
        self.configure_async(provider_config).await
    }

    /// Sends Terraform's ConfigureProvider RPC.
    #[tracing::instrument(
        level = "debug",
        skip(self, provider_config),
        fields(
            provider = %self.installation.address,
            protocol_version = self.protocol_version
        )
    )]
    pub async fn configure_async(&mut self, provider_config: &Value) -> Result<()> {
        debug!(
            checkpoint = "tfp.lifecycle.07.configure_started",
            provider = %self.installation.address,
            version = %self.installation.version,
            executable = %self.installation.executable.display(),
            pid = ?self.child.as_ref().and_then(Child::id),
            protocol_version = self.protocol_version,
            operation = "ConfigureProvider",
            "Terraform provider lifecycle checkpoint"
        );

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

        debug!(
            checkpoint = "tfp.lifecycle.08.configure_response",
            provider = %self.installation.address,
            pid = ?self.child.as_ref().and_then(Child::id),
            protocol_version = self.protocol_version,
            operation = "ConfigureProvider",
            diagnostic_count = configured.diagnostics.len(),
            "Terraform provider lifecycle checkpoint"
        );

        self.record_configure_response(&configured)
    }

    /// Processes diagnostics returned by ConfigureProvider.
    fn record_configure_response(
        &mut self,
        configured: &configure_provider::Response,
    ) -> Result<()> {
        for diagnostic in &configured.diagnostics {
            let severity =
                crate::protocol::generated::diagnostic::Severity::try_from(diagnostic.severity)
                    .unwrap_or(crate::protocol::generated::diagnostic::Severity::Invalid);

            let attribute = diagnostic
                .attribute
                .as_ref()
                .map(utils::format_attribute_path);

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

    /// Returns the translated Strata provider schema.
    pub fn schema(&self) -> &ProviderSchema {
        &self.schema
    }

    /// Returns Terraform's GetMetadata response.
    ///
    /// Protocol v5 providers may omit this optional RPC, in which case
    /// the response contains its default values.
    pub fn metadata(&self) -> &GetMetadataResponse {
        &self.metadata
    }

    /// Drains accumulated warning diagnostics from previous RPCs.
    pub fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.diagnostics)
    }

    /// Sends StopProvider and waits for the plugin process to exit.
    ///
    /// If the RPC fails or the process does not exit in time, the child
    /// process is terminated to avoid leaving an orphan behind.
    #[tracing::instrument(
        level = "debug",
        skip(self),
        fields(provider = %self.installation.address)
    )]
    pub async fn shutdown(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };

        info!(
            provider = %self.installation.address,
            "Stopping Terraform provider"
        );

        let response = tokio::time::timeout(
            SHUTDOWN_TIMEOUT,
            utils::unary_rpc_async::<_, crate::protocol::generated::stop_provider::Response>(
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

        if let Err(error) = stop_child(&mut child).await {
            terminate_child(&mut child).await;
            return Err(error);
        }

        if !response.error.is_empty() {
            anyhow::bail!("Terraform provider StopProvider failed: {}", response.error);
        }

        Ok(())
    }
}
