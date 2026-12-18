#![recursion_limit = "256"]

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_verbosity_flag::{Verbosity, WarnLevel};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;
use std::{
    error::Error,
    fmt, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use strata_core::{
    DownloadProgress,
    config::StrataConfiguration,
    manifest::ProviderAddress,
};
use strata_engine::{ApplyProgress, Engine};
use strata_mcp::server;
use strata_registry::{RemoteProviderAddress, strata::StrataRegistryClient, terraform::TerraformRegistryClient};

use crate::util::install_completion;

mod logs;
mod util;

#[derive(Subcommand)]
enum ProviderCommands {
    Install {
        name: String,
        version: Option<String>,
        #[arg(long)]
        terraform: bool,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum StateCommands {
    List,
    Show { name: String },
}

#[derive(Args)]
struct ApplyArgs {
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Args)]
struct DestroyArgs {
    #[arg(long)]
    auto_approve: bool,
}

#[derive(Subcommand)]
enum Commands {
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    Init,
    Plan,
    Apply(ApplyArgs),
    Destroy(DestroyArgs),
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
    command: Option<Commands>,
    #[arg(long, conflicts_with = "lsp")]
    mcp: bool,

    #[arg(long, global = true, default_value = ".")]
    project: PathBuf,

    #[arg(long, conflicts_with = "mcp")]
    lsp: bool,

    #[arg(long, requires = "lsp")]
    stdio: bool,

    #[command(flatten)]
    verbosity: Verbosity<WarnLevel>,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        let report = miette::Report::new(CliDiagnostic(err));
        eprintln!("{report:?}");
        std::process::exit(1);
    }
}

#[derive(Debug)]
struct CliDiagnostic(anyhow::Error);

impl fmt::Display for CliDiagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Error for CliDiagnostic {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.chain().nth(1)
    }
}

impl miette::Diagnostic for CliDiagnostic {}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs,
        path::PathBuf,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const DOTENV_TEST_MODE: &str = "STRATA_INTERNAL_DOTENV_TEST_MODE";
    const DOTENV_TEST_VALUE: &str = "STRATA_INTERNAL_DOTENV_TEST_VALUE";
    const DOTENV_PROCESS_VALUE: &str = "STRATA_INTERNAL_DOTENV_PROCESS_VALUE";
    const DOTENV_SECRET_MODE: &str = "STRATA_INTERNAL_DOTENV_SECRET_MODE";
    const DOTENV_SECRET_VALUE: &str = "STRATA_INTERNAL_DOTENV_SECRET_VALUE";
    const DOTENV_SECRET_CONTENT: &str = "test-dotenv-secret-do-not-print";
    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TestProject(PathBuf);

    impl TestProject {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "strata-cli-dotenv-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn miette_diagnostic_preserves_operation_and_provider_error_context() {
        let error = anyhow::anyhow!("provider trap")
            .context("failed to execute Create for resource `local_file.test`");
        let diagnostic = CliDiagnostic(error);

        assert_eq!(
            diagnostic.to_string(),
            "failed to execute Create for resource `local_file.test`"
        );
        assert_eq!(diagnostic.source().unwrap().to_string(), "provider trap");

        let rendered = format!("{:?}", miette::Report::new(diagnostic));
        assert!(rendered.contains("failed to execute Create"));
        assert!(rendered.contains("provider trap"));
    }

    #[test]
    fn plan_attribute_output_redacts_sensitive_values() {
        let secret = "plan-output-secret";
        let line = plan_attribute_line("password", None, Some(&secret), true).unwrap();

        assert_eq!(line, "password = (sensitive value)");
        assert!(!line.contains(secret));
    }

    #[test]
    fn apply_and_destroy_accept_auto_approve_flag() {
        let apply = StrataCli::try_parse_from(["strata", "apply", "--auto-approve"]).unwrap();
        assert!(matches!(
            apply.command,
            Some(Commands::Apply(ApplyArgs { auto_approve: true }))
        ));
        let destroy = StrataCli::try_parse_from(["strata", "destroy", "--auto-approve"]).unwrap();
        assert!(matches!(
            destroy.command,
            Some(Commands::Destroy(DestroyArgs { auto_approve: true }))
        ));
        assert!(confirm_action("Apply changes", true).unwrap());
    }

    #[test]
    fn dotenv_bootstrap_loads_once_with_process_precedence_and_sanitized_errors() {
        let Some(mode) = std::env::var_os(DOTENV_TEST_MODE) else {
            let present = TestProject::new();
            fs::write(
                present.0.join(".env"),
                format!("{DOTENV_TEST_VALUE}=from-dotenv\n{DOTENV_PROCESS_VALUE}=from-dotenv\n"),
            )
            .unwrap();
            run_dotenv_test_child(&present.0, "present");

            let missing = TestProject::new();
            run_dotenv_test_child(&missing.0, "missing");

            let malformed = TestProject::new();
            fs::write(
                malformed.0.join(".env"),
                format!("{DOTENV_TEST_VALUE}=SECRET_ENV_VALUE\nINVALID=\"SECRET_ENV_VALUE\n"),
            )
            .unwrap();
            run_dotenv_test_child(&malformed.0, "malformed");
            return;
        };

        match mode.to_str() {
            Some("present") => {
                load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
                assert!(
                    std::env::var(DOTENV_TEST_VALUE).is_ok_and(|value| value == "from-dotenv"),
                    "dotenv variable was not loaded"
                );
                assert!(
                    std::env::var(DOTENV_PROCESS_VALUE).is_ok_and(|value| value == "from-process"),
                    "process environment did not take precedence"
                );
            }
            Some("missing") => {
                load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
                assert!(std::env::var_os(DOTENV_TEST_VALUE).is_none());
            }
            Some("malformed") => {
                let error = load_project_dotenv(&std::env::current_dir().unwrap()).unwrap_err();
                let message = format!("{error:#}");
                assert!(message.contains("Invalid syntax in `.env`"));
                assert!(!message.contains("SECRET_ENV_VALUE"));
            }
            _ => panic!("invalid dotenv test mode"),
        }
    }

    #[test]
    fn dotenv_secret_is_loaded_before_starlark_evaluation() {
        let Some(mode) = std::env::var_os(DOTENV_SECRET_MODE) else {
            let project = TestProject::new();
            fs::write(
                project.0.join(".env"),
                format!("{DOTENV_SECRET_VALUE}={DOTENV_SECRET_CONTENT}\n"),
            )
            .unwrap();
            fs::write(
                project.0.join("main.strata"),
                format!(
                    "resource(\"thing\", \"secret\", {{\"value\": secret(\"{DOTENV_SECRET_VALUE}\")}})"
                ),
            )
            .unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::dotenv_secret_is_loaded_before_starlark_evaluation",
                    "--nocapture",
                ])
                .current_dir(&project.0)
                .env(DOTENV_SECRET_MODE, "child")
                .env_remove(DOTENV_SECRET_VALUE)
                .output()
                .unwrap();
            let output_text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.status.success(), "dotenv secret child test failed");
            assert!(
                !output_text.contains(DOTENV_SECRET_CONTENT),
                "secret value appeared in test output"
            );
            return;
        };

        assert_eq!(mode, "child");
        load_project_dotenv(&std::env::current_dir().unwrap()).unwrap();
        let schema = serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                "thing": {
                    "attributes": {
                        "value": {"type": "string", "required": true}
                    }
                }
            }
        }))
        .unwrap();
        let mut engine = Engine::with_providers(BTreeMap::from([("test".to_owned(), schema)]));
        let definitions = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(engine.parse_configuration())
            .unwrap();
        assert!(
            definitions.len() == 1
                && definitions[0].attributes["value"] == DOTENV_SECRET_CONTENT
                && definitions[0].sensitive_attributes.contains("value"),
            "dotenv secret was not evaluated as a sensitive value"
        );
        assert!(
            !format!("{:?}", definitions[0]).contains(DOTENV_SECRET_CONTENT),
            "debug output exposed the secret value"
        );
    }

    fn run_dotenv_test_child(project_root: &Path, mode: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::dotenv_bootstrap_loads_once_with_process_precedence_and_sanitized_errors",
                "--nocapture",
            ])
            .current_dir(project_root)
            .env(DOTENV_TEST_MODE, mode)
            .env_remove(DOTENV_TEST_VALUE)
            .env_remove(DOTENV_PROCESS_VALUE)
            .env(
                DOTENV_PROCESS_VALUE,
                if mode == "present" {
                    "from-process"
                } else {
                    ""
                },
            )
            .output()
            .unwrap();
        let output_text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "dotenv child test failed");
        assert!(
            !output_text.contains("SECRET_ENV_VALUE")
                && !output_text.contains("from-dotenv")
                && !output_text.contains("from-process"),
            "dotenv values appeared in diagnostics or logs"
        );
    }
}

async fn run() -> Result<()> {
    let args = StrataCli::parse();
    let mut command = StrataCli::command();

    logs::init_logging(&args.verbosity.to_string())?;
    load_project_dotenv(&args.project)?;

    if args.mcp {
        server(Some(args.project)).await?;
        return Ok(());
    }

    if args.lsp {
        strata_lsp::run(args.project)?;
        return Ok(());
    }

    match args.command {
        Some(Commands::Completions { shell }) => install_completion(&mut command, shell)?,
        Some(Commands::Init) => Engine::from_project_root(&args.project)?.init()?,
        Some(Commands::Plan) => {
            let mut engine = Engine::from_project_root(&args.project)?;
            let spinner = progress_spinner("Planning...")?;
            let result = engine.plan().await;
            let plan = finish_engine(&mut engine, result, &spinner).await?;
            if plan.changes.is_empty() {
                println!("No resources to reconcile.");
            }
            for change in plan.changes {
                println!(
                    "{} {} ({})",
                    change.operation, change.resource_id.0, change.resource_type.0
                );
                for attribute in change.attribute_changes {
                    if let Some(line) = plan_attribute_line(
                        &attribute.name,
                        attribute.current.as_ref(),
                        attribute.desired.as_ref(),
                        attribute.sensitive,
                    ) {
                        println!("  {line}");
                    }
                }
            }
        }
        Some(Commands::Apply(apply_args)) => {
            if confirm_action("Apply changes", apply_args.auto_approve)? {
                let mut engine = Engine::from_project_root(&args.project)?;
                let spinner = progress_spinner("Planning...")?;
                let result = engine
                    .apply_with_progress_and_status(
                        |progress| print_progress(&spinner, progress),
                        |status| spinner.set_message(status),
                    )
                    .await;
                let summary = finish_engine(&mut engine, result, &spinner).await?;
                println!(
                    "\n{} Resources: {} created, {} updated, {} deleted.",
                    "Apply complete!".green(),
                    summary.created.green(),
                    summary.updated.yellow(),
                    summary.deleted.red()
                );
            } else {
                println!("Apply cancelled.");
            }
        }
        Some(Commands::Destroy(destroy_args)) => {
            if confirm_action("Destroy all managed resources", destroy_args.auto_approve)? {
                let mut engine = Engine::from_project_root(&args.project)?;
                let spinner = progress_spinner("Planning...")?;
                let result = engine
                    .destroy_with_progress_and_status(
                        |progress| print_progress(&spinner, progress),
                        |status| spinner.set_message(status),
                    )
                    .await;
                let destroyed = finish_engine(&mut engine, result, &spinner).await?;
                println!(
                    "\n{} Resources: {destroyed} destroyed.",
                    "Destroy complete!".red()
                );
            } else {
                println!("Destroy cancelled.");
            }
        }
        Some(Commands::Providers) => {
            let engine = Engine::from_project_root(&args.project)?;
            let providers = engine.providers()?;

            println!("{}", "Installed providers".bold());

            if providers.is_empty() {
                println!("{}", "No providers installed.".dimmed());
                return Ok(());
            }

            let name_width = providers
                .iter()
                .map(|p| p.address.name.len())
                .max()
                .unwrap_or(4)
                .max(4);

            let version_width = providers
                .iter()
                .map(|p| p.version.len())
                .max()
                .unwrap_or(7)
                .max(7);

            println!(
                "\n{:<name_width$}  {:<version_width$}  {}",
                "NAME".bold(),
                "VERSION".bold(),
                "SOURCE".bold(),
            );

            for provider in &providers {
                println!(
                    "{:<name_width$}  {:<version_width$}  {}",
                    provider.address.name.cyan(),
                    provider.version,
                    provider.address.to_string().dimmed(),
                );
            }

            println!(
                "\n{}",
                format!("{} providers installed", providers.len()).dimmed()
            );
        }
        Some(Commands::Validate) => {
            let mut engine = Engine::from_project_root(&args.project)?;
            println!("Validating configuration...\n");
            let diagnostics = engine.analyze_configuration(&[]).await;
            let mut errors = 0;
            let mut warnings = 0;
            for diagnostic in diagnostics {
                match diagnostic.severity {
                    strata_config::DiagnosticSeverity::Error => errors += 1,
                    strata_config::DiagnosticSeverity::Warning => warnings += 1,
                    strata_config::DiagnosticSeverity::Information => {}
                }
                println!(
                    "{}:{}:{}: {}: {}",
                    diagnostic.file.display(),
                    diagnostic.range.start.line + 1,
                    diagnostic.range.start.column + 1,
                    match diagnostic.severity {
                        strata_config::DiagnosticSeverity::Error => "error",
                        strata_config::DiagnosticSeverity::Warning => "warning",
                        strata_config::DiagnosticSeverity::Information => "info",
                    },
                    diagnostic.message
                );
            }
            if errors > 0 {
                bail!(
                    "Validation failed: {errors} {}, {warnings} {}",
                    if errors == 1 { "error" } else { "errors" },
                    if warnings == 1 { "warning" } else { "warnings" }
                );
            }
            println!("Validation succeeded: no errors found ({warnings} warnings).");
        }
        Some(Commands::Provider { command }) => match command {
            ProviderCommands::Install {
                name,
                version,
                terraform,
            } => {
                let config_path = args.project.join(".strata").join("config.toml");

                let config: StrataConfiguration = toml::from_str(
                    &fs::read_to_string(&config_path)
                        .with_context(|| format!("failed to read {}", config_path.display()))?,
                )?;

                if terraform {
                    let address: RemoteProviderAddress = name
                        .parse()
                        .context("expected provider address: [registry/]namespace/name")?;

                    let address: ProviderAddress = address.resolve(&config).await?;

                    let arch = match std::env::consts::ARCH {
                        "x86_64" => "amd64",
                        "aarch64" => "arm64",
                        arch => arch,
                    };

                    let platform = format!("{}_{}", std::env::consts::OS, arch);

                    let (tx, mut rx) = tokio::sync::mpsc::channel(32);

                    let address_for_install = address.clone();
                    let project_root = args.project.clone();
                    let platform_for_install = platform.clone();

                    let handle = tokio::spawn(async move {
                        TerraformRegistryClient::new()
                            .install(
                                &address_for_install,
                                version.as_deref(),
                                &platform_for_install,
                                &project_root,
                                tx,
                            )
                            .await
                    });

                    let progress = ProgressBar::new_spinner();

                    progress.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);

                    progress.enable_steady_tick(Duration::from_millis(100));
                    progress.set_message(format!("Installing {address}..."));

                    let mut has_content_length = false;

                    while let Some(event) = rx.recv().await {
                        match event {
                            DownloadProgress::Started { total } => match total {
                                Some(total) => {
                                    has_content_length = true;

                                    progress.set_style(
                            ProgressStyle::with_template(
                                "{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})"
                            )?
                            .progress_chars("━━╸─")
                        );

                                    progress.set_length(total);
                                    progress.set_message(format!("Downloading {address}..."));
                                }

                                None => {
                                    progress.set_style(ProgressStyle::with_template(
                                        "{spinner:.cyan} {msg}",
                                    )?);

                                    progress.enable_steady_tick(Duration::from_millis(100));

                                    progress.set_message(format!("Downloading {address}..."));
                                }
                            },

                            DownloadProgress::Progress { downloaded } => {
                                if has_content_length {
                                    progress.set_position(downloaded);
                                } else {
                                    progress.set_message(format!(
                                        "Downloading {address}... {}",
                                        HumanBytes(downloaded)
                                    ));
                                }
                            }

                            DownloadProgress::Finished => {
                                progress.set_style(ProgressStyle::with_template(
                                    "{spinner:.cyan} {msg}",
                                )?);

                                progress.enable_steady_tick(Duration::from_millis(100));

                                progress.set_message("Verifying and extracting provider...");
                            }
                        }
                    }

                    let result = handle.await;

                    progress.finish_and_clear();

                    let installation = result??;

                    println!(
                        "{}",
                        format!(
                            "Installed Terraform provider {} v{} ({})",
                            installation.address, installation.version, installation.platform
                        )
                        .bold()
                        .green()
                    );
                } else {
                    let registry_url = config
                        .strata_registries
                        .get("strata")
                        .context("Strata registry 'strata' is not configured")?;

                    let (tx, mut rx) = tokio::sync::mpsc::channel(32);

                    let client = StrataRegistryClient::new(registry_url)?;
                    let registry = client.fetch_registry().await?;
                    let metadata = client.fetch_provider(&registry, &name).await?;
                    let entry = registry
                        .providers
                        .get(&name)
                        .context("Provider entry disappeared from registry")?;

                    let provider_path = entry.path.clone();

                    let client_for_download = client;
                    let version_for_download = version.clone();

                    let handle = tokio::spawn(async move {
                        client_for_download
                            .download_provider(
                                &metadata,
                                &provider_path,
                                version_for_download.as_deref(),
                                tx,
                            )
                            .await
                    });

                    let progress = ProgressBar::new_spinner();
                    progress.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
                    progress.enable_steady_tick(Duration::from_millis(100));
                    progress.set_message(format!("Downloading {name}..."));

                    let mut has_content_length = false;

                    while let Some(event) = rx.recv().await {
                        match event {
                            DownloadProgress::Started { total: Some(total) } => {
                                has_content_length = true;

                                progress.set_style(
                                    ProgressStyle::with_template(
                                        "{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})",
                                    )?
                                    .progress_chars("━━╸─"),
                                );

                                progress.set_length(total);
                            }

                            DownloadProgress::Started { total: None } => {
                                progress.set_style(ProgressStyle::with_template(
                                    "{spinner:.cyan} {msg}",
                                )?);
                            }

                            DownloadProgress::Progress { downloaded } => {
                                if has_content_length {
                                    progress.set_position(downloaded);
                                } else {
                                    progress.set_message(format!(
                                        "Downloading {name}... {}",
                                        indicatif::HumanBytes(downloaded)
                                    ));
                                }
                            }

                            DownloadProgress::Finished => {
                                progress.set_style(ProgressStyle::with_template(
                                    "{spinner:.cyan} {msg}",
                                )?);
                                progress.set_message("Verifying and extracting provider...");
                            }
                        }
                    }

                    let result = handle.await;

                    progress.finish_and_clear();

                    let downloaded = result??;

                    let installation_dir =
                        args.project.join(".strata").join("providers").join(&name);

                    tokio::fs::create_dir_all(&installation_dir).await?;

                    tokio::fs::write(installation_dir.join("provider.wasm"), downloaded.binary)
                        .await?;

                    tokio::fs::write(installation_dir.join("manifest.toml"), downloaded.manifest)
                        .await?;

                    println!(
                        "{}",
                        format!("Installed Strata provider {} v{}", name, downloaded.version)
                            .bold()
                            .green()
                    );
                }
            }
            ProviderCommands::Delete { name } => {
                let installation_dir = args.project.join(".strata").join("providers").join(&name);

                if !installation_dir.exists() {
                    bail!("Provider `{name}` is not installed");
                }

                tokio::fs::remove_dir_all(&installation_dir)
                    .await
                    .with_context(|| format!("failed to delete provider `{name}`"))?;

                println!("{}", format!("Deleted provider {}", name).red());
            }
        },
        Some(Commands::State { command: _ }) => todo!(),
        None => {
            use clap::CommandFactory;

            StrataCli::command().print_help()?;
            println!();
        }
    }

    Ok(())
}

fn progress_spinner(message: &'static str) -> Result<ProgressBar> {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}")?);
    spinner.set_message(message);
    spinner.enable_steady_tick(Duration::from_millis(100));
    Ok(spinner)
}

async fn finish_engine<T>(
    engine: &mut Engine,
    result: Result<T>,
    spinner: &ProgressBar,
) -> Result<T> {
    spinner.set_message("Shutting down providers...");
    let shutdown = engine.shutdown_providers().await;
    spinner.finish_and_clear();
    match (result, shutdown) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(operation_error), Err(shutdown_error)) => {
            Err(operation_error
                .context(format!("provider shutdown also failed: {shutdown_error:#}")))
        }
    }
}

fn confirm_action(action: &str, auto_approve: bool) -> Result<bool> {
    if auto_approve {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!("confirmation required; pass `--auto-approve` to proceed without a prompt");
    }

    print!("{action}? [y/N] ");
    io::stdout()
        .flush()
        .context("failed to write confirmation prompt")?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("failed to read confirmation")?;

    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print_progress(spinner: &ProgressBar, progress: &ApplyProgress) {
    let marker = match progress.marker {
        "+" => progress.marker.green().to_string(),
        "~" => progress.marker.yellow().to_string(),
        "-" => progress.marker.red().to_string(),
        _ => progress.marker.to_owned(),
    };
    spinner.println(format!(
        "{} {} ({})\n  Resource {} successfully.",
        marker,
        progress.resource_id.0,
        progress.resource_type.0,
        progress.action.green()
    ));
}

fn plan_attribute_line<T: fmt::Display>(
    name: &str,
    current: Option<&T>,
    desired: Option<&T>,
    sensitive: bool,
) -> Option<String> {
    let display = |value: &T| {
        if sensitive {
            "(sensitive value)".to_owned()
        } else {
            value.to_string()
        }
    };

    match (current, desired) {
        (None, Some(desired)) => Some(format!("{name} = {}", display(desired))),
        (Some(current), None) => Some(format!("{name} = {} -> (removed)", display(current))),
        (Some(current), Some(desired)) => Some(format!(
            "{name} = {} -> {}",
            display(current),
            display(desired)
        )),
        (None, None) => None,
    }
}

fn load_project_dotenv(project_root: &Path) -> Result<()> {
    let path = project_root.join(".env");
    match std::fs::metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!("`.env` in the project root must be a regular file.")
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| "failed to inspect `.env` in the project root");
        }
    }

    match dotenvy::from_path(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.not_found() => Ok(()),
        Err(dotenvy::Error::Io(error)) => Err(error).context("failed to read `.env`"),
        Err(dotenvy::Error::LineParse(_, _)) => bail!("Invalid syntax in `.env` file."),
        Err(dotenvy::Error::EnvVar(_)) => {
            bail!("Invalid environment-variable expansion in `.env` file.")
        }
        Err(_) => Err(anyhow!("Failed to load `.env` file.")),
    }
}
