use tracing_subscriber::{EnvFilter, FmtSubscriber};

pub fn init_logging(filter: &str) -> anyhow::Result<()> {
    let subscriber = FmtSubscriber::builder()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter)),
        )
        .finish();

    tracing::subscriber::set_global_default(subscriber)?;

    Ok(())
}
