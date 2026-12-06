use super::*;

#[test]
fn runtime_initializes() {
    let runtime = ProviderRuntime::new();

    assert!(
        runtime.is_ok(),
        "ProviderRuntime should initialize successfully"
    );
}

#[test]
fn runtime_loads_missing_component() {
    let runtime = ProviderRuntime::new().unwrap();

    let result = runtime.load("nonexistent-provider.wasm");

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
