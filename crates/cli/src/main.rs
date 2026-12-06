use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use clap_verbosity_flag::{OffLevel, Verbosity};
use owo_colors::OwoColorize;
use strata_engine::Engine;

use crate::util::install_completion;

mod logs;
mod util;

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
    Show { name: String },
}

#[derive(Subcommand)]
enum Commands {
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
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
struct StrataCli {
    #[command(subcommand)]
    command: Commands,
    #[command(flatten)]
    verbosity: Verbosity<OffLevel>,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("{} {}", "Error:".red().bold(), err);

        for cause in err.chain().skip(1) {
            eprintln!("  {} {}", "caused by:".dimmed(), cause);
        }

        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args = StrataCli::parse();
    let mut command = StrataCli::command();

    logs::init_logging(&args.verbosity.to_string())?;

    let engine = Engine::new();

    match args.command {
        Commands::Completions { shell } => install_completion(&mut command, shell)?,
        Commands::Init => engine.init()?,
        Commands::Plan => engine.plan(),
        Commands::Apply => todo!(),
        Commands::Destroy => todo!(),
        Commands::Validate => todo!(),
        Commands::Providers => todo!(),
        Commands::Provider { command: _ } => todo!(),
        Commands::State { command: _ } => todo!(),
    }

    Ok(())
}
