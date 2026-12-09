use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    tonic_prost_build::configure().compile_protos(
        &["proto/tfplugin5.proto", "proto/tfplugin6.proto"],
        &["proto"],
    )?;

    Ok(())
}
