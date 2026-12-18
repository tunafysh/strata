use super::*;

#[test]
fn runtime_initializes() {
    let runtime = ProviderRuntime::new();

    assert!(
        runtime.is_ok(),
        "ProviderRuntime should initialize successfully"
    );
}

#[tokio::test]
async fn runtime_initializes_inside_an_existing_tokio_runtime() {
    let runtime = ProviderRuntime::new().unwrap();
    tokio::task::yield_now().await;
    assert!(runtime.load("nonexistent-provider.wasm").await.is_err());
}

#[tokio::test]
async fn runtime_loads_missing_component() {
    let runtime = ProviderRuntime::new().unwrap();

    let result = runtime.load("nonexistent-provider.wasm").await;

    assert!(result.is_err());
}

#[test]
fn provider_state_starts_with_process_capability_disabled() {
    // A minimal state test needs a WASI context.
    let state = ProviderState {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        process_enabled: false,
    };

    assert!(!state.process_enabled);
}

#[test]
fn provider_state_can_enable_process_capability() {
    let state = ProviderState {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        process_enabled: true,
    };

    assert!(state.process_enabled);
}

#[tokio::test]
async fn async_process_host_call_propagates_disabled_capability_error() {
    let mut state = ProviderState {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        process_enabled: false,
    };
    let error = bindings::strata::process::process::Host::execute(
        &mut state,
        Command {
            program: "unused".to_owned(),
            args: Vec::new(),
        },
    )
    .await
    .unwrap_err();

    assert!(error.contains("process capability is disabled"));
}

#[cfg(unix)]
#[tokio::test]
async fn async_process_host_call_runs_enabled_command() {
    let mut state = ProviderState {
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        process_enabled: true,
    };
    let output = bindings::strata::process::process::Host::execute(
        &mut state,
        Command {
            program: "/bin/echo".to_owned(),
            args: vec!["host-call".to_owned()],
        },
    )
    .await
    .unwrap();

    assert_eq!(output.stdout.trim(), "host-call");
    assert_eq!(output.exit_code, 0);
}
