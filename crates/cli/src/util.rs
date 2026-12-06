use anyhow::Result;
use clap::Command;
use clap_complete::{Shell, generate};
use std::fs;

pub fn install_completion(args: &mut Command, shell: Shell) -> Result<()> {
    let mut buffer = Vec::<u8>::new();

    generate(shell, args, "strata", &mut buffer);

    let home =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;

    let (directory, filename) = match shell {
        Shell::Zsh => (home.join(".zsh/completions"), "_strata"),
        Shell::Bash => (
            home.join(".local/share/bash-completion/completions"),
            "strata",
        ),
        Shell::Fish => (home.join(".config/fish/completions"), "strata.fish"),
        Shell::PowerShell => {
            return Err(anyhow::anyhow!(
                "Automatic PowerShell completion installation is not supported yet"
            ));
        }
        _ => return Err(anyhow::anyhow!("Unsupported shell")),
    };

    fs::create_dir_all(&directory)?;
    fs::write(directory.join(filename), buffer)?;

    if shell == Shell::Zsh {
        let zshrc = home.join(".zshrc");

        let config = fs::read_to_string(&zshrc).unwrap_or_default();

        if !config.contains("compinit") {
            let mut config = config;

            config.push_str(
                "\n# Strata shell completions\n\
                 fpath=(~/.zsh/completions $fpath)\n\
                 autoload -Uz compinit\n\
                 compinit\n",
            );

            fs::write(zshrc, config)?;
        }
    }

    Ok(())
}
