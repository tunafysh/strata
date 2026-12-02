use anyhow::Result;
use clap::{Parser, Subcommand};
use clap_verbosity_flag::Verbosity;

mod logs;

#[derive(Subcommand)]
enum ProviderCommands {
    Install {
        name: String,
        version: Option<String>,
    },
}

#[derive(Subcommand)]
enum StateCommands {
    List,
    Show {
        name: String
    }
}

#[derive(Subcommand)]
enum Commands {
    Init,
    Plan,
    Apply,
    Destroy,
    Validate,
    Providers,
    Provider {
        #[command(subcommand)]
        command: ProviderCommands,
    },
    State {
        #[command(subcommand)]
        command: StateCommands,
    },
}

#[derive(Parser)]
#[clap(about = "A rust based infrastructure orchestration engine.")]
#[clap(version)]
struct AnvilCli {
    #[command(subcommand)]
    command: Commands,
    #[command(flatten)]
    verbosity: Verbosity
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = AnvilCli::parse();
    logs::init_logging(&args.verbosity.to_string())?;

    match args.command {
        Commands::Init => todo!(),
        Commands::Plan => todo!(),
        Commands::Apply => todo!(),
        Commands::Destroy => todo!(),
        Commands::Validate => todo!(),
        Commands::Providers => todo!(),
        Commands::Provider { command } => todo!(),
        Commands::State { command } => todo!(),
    }

    Ok(())
}