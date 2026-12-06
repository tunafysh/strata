use std::{path::Path, process};

use anyhow::Result;
use strata_core::provider::Provider;
use wasmtime::{
    Engine, Store,
    component::{Component, HasSelf, Linker, ResourceTable},
};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView, p2};

use crate::bindings::{
    ProviderWorld,
    strata::process::process::{Command, Output},
};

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
            exit_code: result.status.code().unwrap_or_default().into(),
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
        let path = path.as_ref();

        Ok(Component::from_file(&self.engine, path)?)
    }

    pub fn instantiate(&self, provider: Provider) -> Result<ProviderInstance> {
        let component = Component::from_file(&self.engine, provider.wasm_path)?;

        let mut wasi = WasiCtxBuilder::new();

        if provider.manifest.capabilities.filesystem {
            wasi.preopened_dir(&provider.data_dir, "/data", FsPerms::ReadWrite)?;

            wasi.preopened_dir(&provider.project_dir, "/project", FsPerms::ReadWrite)?;
        }

        if provider.manifest.capabilities.environment {
            let env_path = provider.project_dir.join(".env");

            if env_path.exists() {
                let env_vars = dotenvy::from_path_iter(env_path)?.collect::<Result<Vec<_>, _>>()?;

                wasi.envs(&env_vars);
            }

            wasi.envs(&std::env::vars().collect::<Vec<(String, String)>>());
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
