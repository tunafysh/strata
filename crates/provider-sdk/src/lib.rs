pub mod bindings {
    wit_bindgen::generate!({
        path: "./wit/provider",
        world: "strata:provider/provider-world@0.1.0",
        generate_all,
        pub_export_macro: true,
        default_bindings_module: "$crate::bindings",
    });
}

pub use bindings::export;
pub use bindings::exports::strata::provider::provider::{
    Guest, ProviderError, ResourceDefinition, ResourceState,
};
