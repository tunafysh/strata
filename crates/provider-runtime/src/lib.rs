use std::path::Path;

use anyhow::{Context, Result, bail};
use strata_core::{
    provider::Provider,
    resource::{
        OperationInput, OperationOutput, ResourceDefinition, ResourceId, ResourceOperation,
        ResourceState, ResourceType,
    },
};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, HasSelf, Linker, ResourceTable},
};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView, p2};

use crate::bindings::{
    ProviderWorld,
    exports::strata::provider::provider::{
        ResourceDefinition as WitResourceDefinition, ResourceState as WitResourceState,
    },
    strata::process::process::{Command, Output},
};

mod component_cache;

pub(crate) mod bindings {
    wasmtime::component::bindgen!({
        path: "../provider-sdk/wit/provider",
        world: "strata:provider/provider-world@0.1.0",
        imports: { default: async, },
        exports: { default: async, },
    });
}

/// Per-instance WASI and host capability state attached to a Wasmtime [`Store`].
pub struct ProviderState {
    wasi: WasiCtx,
    table: ResourceTable,
    process_enabled: bool,
}

impl bindings::strata::process::process::Host for ProviderState {
    async fn execute(
        &mut self,
        cmd: Command,
    ) -> Result<Output, wasmtime::component::__internal::String> {
        if !self.process_enabled {
            tracing::warn!(
                program = %cmd.program,
                "Blocked provider process execution because process capability is disabled"
            );
            return Err("process capability is disabled".into());
        }

        tracing::debug!(
            program = %cmd.program,
            arg_count = cmd.args.len(),
            "Executing provider host process command"
        );

        let result = tokio::process::Command::new(cmd.program)
            .args(cmd.args)
            .output()
            .await
            .map_err(|e| e.to_string())?;

        let stdout = String::from_utf8_lossy(&result.stdout).to_string();
        let stderr = String::from_utf8_lossy(&result.stderr).to_string();

        let output = Output {
            stdout,
            stderr,
            exit_code: result.status.code().unwrap_or_default(),
        };

        Ok(output)
    }
}

impl WasiView for ProviderState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// Instantiated WebAssembly provider component bound to its Wasmtime store.
pub struct ProviderInstance {
    pub store: Store<ProviderState>,
    pub instance: ProviderWorld,
}

impl ProviderInstance {
    /// Passes provider-level JSON configuration to the WASM component's `configure` export.
    #[tracing::instrument(level = "debug", skip(self, config))]
    pub async fn configure(&mut self, config: &str) -> anyhow::Result<()> {
        let provider = self.instance.strata_provider_provider();

        let result = provider.call_configure(&mut self.store, config).await?;

        result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))
    }

    /// Queries the provider's JSON schema definition via `get-schema`.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn get_schema(&mut self) -> anyhow::Result<String> {
        let provider = self.instance.strata_provider_provider();

        let result = provider.call_get_schema(&mut self.store).await?;

        result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))
    }

    /// Reads live state for `address` from the provider, returning `None` if absent.
    #[tracing::instrument(
        level = "debug",
        skip(self),
        fields(resource_id = %address, resource_type = %resource_type.0)
    )]
    pub async fn read(
        &mut self,
        address: &str,
        resource_type: ResourceType,
    ) -> anyhow::Result<Option<ResourceState>> {
        let provider = self.instance.strata_provider_provider();
        let result = provider.call_read(&mut self.store, address).await?;
        let state = result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))?;

        let Some(state) = state else {
            return Ok(None);
        };
        from_wit_state(state, address, resource_type, "reading").map(Some)
    }

    /// Queries a data source. This is separate from managed resource refresh.
    #[tracing::instrument(
        level = "debug",
        skip(self, definition),
        fields(
            resource_id = %definition.address.0,
            resource_type = %definition.resource_type.0
        )
    )]
    pub async fn read_data_source(
        &mut self,
        definition: ResourceDefinition,
    ) -> anyhow::Result<ResourceState> {
        let expected_address = definition.address.0.clone();
        let resource_type = definition.resource_type.clone();
        let definition = to_wit_definition(definition)?;
        let provider = self.instance.strata_provider_provider();
        let result = provider
            .call_read_data_source(&mut self.store, &definition)
            .await?;
        let state = result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))?;
        from_wit_state(
            state,
            &expected_address,
            resource_type,
            "executing resource",
        )
    }

    /// Executes a `Create`, `Update`, or `Delete` resource operation against the provider component.
    #[tracing::instrument(level = "debug", skip(self, input), fields(?operation))]
    pub async fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> anyhow::Result<OperationOutput> {
        let provider = self.instance.strata_provider_provider();

        match (operation, input) {
            (ResourceOperation::Create, OperationInput::Create { definition }) => {
                let expected_address = definition.address.0.clone();
                let resource_type = definition.resource_type.clone();
                tracing::debug!(
                    resource_id = %expected_address,
                    resource_type = %resource_type.0,
                    "Invoking WASM provider create"
                );
                let definition = to_wit_definition(definition)?;
                let result = provider.call_create(&mut self.store, &definition).await?;
                let state =
                    result.map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
                Ok(OperationOutput::Create(from_wit_state(
                    state,
                    &expected_address,
                    resource_type,
                    "executing resource",
                )?))
            }
            (ResourceOperation::Update, OperationInput::Update { current, desired }) => {
                let expected_address = desired.address.0.clone();
                let resource_type = desired.resource_type.clone();
                tracing::debug!(
                    resource_id = %expected_address,
                    resource_type = %resource_type.0,
                    "Invoking WASM provider update"
                );
                let current = to_wit_state(current)?;
                let desired = to_wit_definition(desired)?;
                let result = provider
                    .call_update(&mut self.store, &current, &desired)
                    .await?;
                let state =
                    result.map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
                Ok(OperationOutput::Update(from_wit_state(
                    state,
                    &expected_address,
                    resource_type,
                    "executing resource",
                )?))
            }
            (ResourceOperation::Delete, OperationInput::Delete { state }) => {
                tracing::debug!(
                    resource_id = %state.address.0,
                    resource_type = %state.resource_type.0,
                    "Invoking WASM provider delete"
                );
                let state = to_wit_state(state)?;
                let result = provider.call_delete(&mut self.store, &state).await?;
                result.map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
                Ok(OperationOutput::Delete)
            }
            (ResourceOperation::Read, OperationInput::Read { .. }) => {
                anyhow::bail!("read operations are not supported by apply execution")
            }
            (operation, input) => {
                anyhow::bail!("provider operation `{operation:?}` does not match input `{input:?}`")
            }
        }
    }
}

fn to_wit_definition(
    definition: strata_core::resource::ResourceDefinition,
) -> anyhow::Result<WitResourceDefinition> {
    Ok(WitResourceDefinition {
        address: definition.address.0,
        resource_type: definition.resource_type.0,
        attributes: serde_json::to_string(&definition.attributes)
            .context("failed to serialize resource definition attributes")?,
    })
}

fn to_wit_state(state: ResourceState) -> anyhow::Result<WitResourceState> {
    Ok(WitResourceState {
        address: state.address.0,
        attributes: serde_json::to_string(&state.attributes)
            .context("failed to serialize resource state attributes")?,
    })
}

fn from_wit_state(
    state: WitResourceState,
    expected_address: &str,
    resource_type: ResourceType,
    operation_label: &str,
) -> anyhow::Result<ResourceState> {
    if state.address != expected_address {
        bail!(
            "provider returned state for `{}` while {operation_label} `{expected_address}`",
            state.address
        );
    }

    let attributes = serde_json::from_str(&state.attributes)
        .context("provider returned resource attributes that are not valid JSON")?;

    Ok(ResourceState {
        address: ResourceId(state.address),
        resource_type,
        attributes,
        create_before_destroy: false,
        provider: None,
        depends_on: Vec::new(),
        sensitive_attributes: Default::default(),
        provider_metadata: Default::default(),
    })
}

/// Wasmtime component runtime responsible for loading, caching, and capability-gating WASM providers.
pub struct ProviderRuntime {
    engine: Engine,
    linker: Linker<ProviderState>,
}

impl ProviderRuntime {
    /// Initializes a Wasmtime engine and links WASI p2 plus `strata:process/process` host bindings.
    pub fn new() -> Result<Self> {
        tracing::debug!("Initializing Wasmtime provider runtime");
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let engine = Engine::new(&config)?;
        let mut linker = Linker::new(&engine);
        p2::add_to_linker_async(&mut linker)?;

        bindings::strata::process::process::add_to_linker::<ProviderState, HasSelf<ProviderState>>(
            &mut linker,
            |state: &mut ProviderState| -> &mut ProviderState { state },
        )?;

        Ok(Self { engine, linker })
    }

    /// Loads a WebAssembly Component from `path`, using the authenticated precompiled `.cwasm` cache.
    #[tracing::instrument(
        level = "debug",
        skip(self, path),
        fields(wasm_path = %path.as_ref().display())
    )]
    pub async fn load(&self, path: impl AsRef<Path>) -> Result<Component> {
        let engine = self.engine.clone();
        let path = path.as_ref().to_owned();
        tokio::task::spawn_blocking(move || component_cache::load(&engine, &path))
            .await
            .context("provider component loading task failed")?
    }

    /// Instantiates `provider` with WASI and process capabilities restricted to `provider.manifest.capabilities`.
    #[tracing::instrument(
        level = "debug",
        skip(self, provider),
        fields(
            provider = %provider.manifest.address,
            version = %provider.manifest.version,
            filesystem = provider.manifest.capabilities.filesystem,
            network = provider.manifest.capabilities.network,
            environment = provider.manifest.capabilities.environment,
            process = provider.manifest.capabilities.process,
        )
    )]
    pub async fn instantiate(&self, provider: Provider) -> Result<ProviderInstance> {
        let component = self.load(&provider.wasm_path).await?;

        let mut wasi = WasiCtxBuilder::new();

        if provider.manifest.capabilities.filesystem {
            wasi.preopened_dir(&provider.data_dir, "/data", FsPerms::ReadWrite)?;

            wasi.preopened_dir(&provider.project_dir, "/project", FsPerms::ReadWrite)?;
        }

        if provider.manifest.capabilities.environment {
            wasi.envs(&std::env::vars().collect::<Vec<_>>());
        }

        if provider.manifest.capabilities.network {
            wasi.allow_tcp(true);
            wasi.allow_udp(true);
            wasi.allow_ip_name_lookup(true);
            wasi.inherit_network();
        }

        let wasi = wasi.build();

        let state = ProviderState {
            wasi,
            table: ResourceTable::new(),
            process_enabled: provider.manifest.capabilities.process,
        };

        let mut store = Store::new(&self.engine, state);

        let instance =
            ProviderWorld::instantiate_async(&mut store, &component, &self.linker).await?;

        Ok(ProviderInstance { store, instance })
    }
}

#[cfg(test)]
mod tests;
