use std::{path::Path, process};

use anyhow::{Context, Result, bail};
use strata_core::{
    provider::Provider,
    resource::{
        OperationInput, OperationOutput, ResourceId, ResourceOperation, ResourceState, ResourceType,
    },
};
use wasmtime::{
    Engine, Store,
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
    });
}

pub struct ProviderState {
    wasi: WasiCtx,
    table: ResourceTable,
    process_enabled: bool,
}

impl bindings::strata::process::process::Host for ProviderState {
    fn execute(&mut self, cmd: Command) -> Result<Output, wasmtime::component::__internal::String> {
        if !self.process_enabled {
            return Err("process capability is disabled".into());
        }

        let result = process::Command::new(cmd.program)
            .args(cmd.args)
            .output()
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

pub struct ProviderInstance {
    pub store: Store<ProviderState>,
    pub instance: ProviderWorld,
}

impl ProviderInstance {
    pub fn configure(&mut self, config: &str) -> anyhow::Result<()> {
        let provider = self.instance.strata_provider_provider();

        let result = provider.call_configure(&mut self.store, config)?;

        result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))
    }

    pub fn get_schema(&mut self) -> anyhow::Result<String> {
        let provider = self.instance.strata_provider_provider();

        let result = provider.call_get_schema(&mut self.store)?;

        result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))
    }

    pub fn read(
        &mut self,
        address: &str,
        resource_type: ResourceType,
    ) -> anyhow::Result<Option<ResourceState>> {
        let provider = self.instance.strata_provider_provider();
        let result = provider.call_read(&mut self.store, address)?;
        let state = result.map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))?;

        let Some(state) = state else {
            return Ok(None);
        };
        if state.address != address {
            bail!(
                "provider returned state for `{}` while reading `{address}`",
                state.address
            );
        }

        let attributes = serde_json::from_str(&state.attributes)
            .context("provider returned resource attributes that are not valid JSON")?;

        Ok(Some(ResourceState {
            address: ResourceId(state.address),
            resource_type,
            attributes,
            depends_on: Vec::new(),
            sensitive_attributes: Default::default(),
            provider_metadata: Default::default(),
        }))
    }

    pub fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> anyhow::Result<OperationOutput> {
        let provider = self.instance.strata_provider_provider();

        match (operation, input) {
            (ResourceOperation::Create, OperationInput::Create { definition }) => {
                let expected_address = definition.address.0.clone();
                let resource_type = definition.resource_type.clone();
                let definition = to_wit_definition(definition)?;
                let result = provider.call_create(&mut self.store, &definition)?;
                let state =
                    result.map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
                Ok(OperationOutput::Create(from_wit_state(
                    state,
                    &expected_address,
                    resource_type,
                )?))
            }
            (ResourceOperation::Update, OperationInput::Update { current, desired }) => {
                let expected_address = desired.address.0.clone();
                let resource_type = desired.resource_type.clone();
                let current = to_wit_state(current)?;
                let desired = to_wit_definition(desired)?;
                let result = provider.call_update(&mut self.store, &current, &desired)?;
                let state =
                    result.map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
                Ok(OperationOutput::Update(from_wit_state(
                    state,
                    &expected_address,
                    resource_type,
                )?))
            }
            (ResourceOperation::Delete, OperationInput::Delete { state }) => {
                let state = to_wit_state(state)?;
                let result = provider.call_delete(&mut self.store, &state)?;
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
) -> anyhow::Result<ResourceState> {
    if state.address != expected_address {
        bail!(
            "provider returned state for `{}` while executing resource `{expected_address}`",
            state.address
        );
    }

    let attributes = serde_json::from_str(&state.attributes)
        .context("provider returned resource attributes that are not valid JSON")?;

    Ok(ResourceState {
        address: ResourceId(state.address),
        resource_type,
        attributes,
        depends_on: Vec::new(),
        sensitive_attributes: Default::default(),
        provider_metadata: Default::default(),
    })
}

pub struct ProviderRuntime {
    engine: Engine,
    linker: Linker<ProviderState>,
}

impl ProviderRuntime {
    pub fn new() -> Result<Self> {
        let engine = Engine::default();
        let mut linker = Linker::new(&engine);
        p2::add_to_linker_sync(&mut linker)?;

        bindings::strata::process::process::add_to_linker::<ProviderState, HasSelf<ProviderState>>(
            &mut linker,
            |state: &mut ProviderState| -> &mut ProviderState { state },
        )?;

        Ok(Self { engine, linker })
    }

    pub fn load(&self, path: impl AsRef<Path>) -> Result<Component> {
        component_cache::load(&self.engine, path.as_ref())
    }

    pub fn instantiate(&self, provider: Provider) -> Result<ProviderInstance> {
        let component = self.load(&provider.wasm_path)?;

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

        let instance = ProviderWorld::instantiate(&mut store, &component, &self.linker)?;

        Ok(ProviderInstance { store, instance })
    }
}

#[cfg(test)]
mod tests;
