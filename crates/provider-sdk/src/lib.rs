mod bindings {
    wit_bindgen::generate!({
        path: "./wit/provider",
        world: "strata:provider/provider-world@0.1.0",
        generate_all,
    });
}

pub use bindings::exports::strata::provider::provider::{
    Guest, ProviderError, ResourceDefinition, ResourceState,
};
