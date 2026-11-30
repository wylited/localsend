//! `localsend config`.

use std::path::Path;

use crate::{
    cli::{self, ConfigArgs, ConfigCommand, Overrides, Settings},
    error::{CliError, Result},
};

/// Execute `localsend config`.
pub async fn run(args: ConfigArgs) -> Result<()> {
    match args.command {
        ConfigCommand::Path => {
            let path = cli::config_path()?;
            cli::ensure_template(&path)?;
            println!("{}", path.display());
            Ok(())
        }
        ConfigCommand::Get { key } => {
            let settings = Settings::load(Overrides::default())?;
            println!("{}", cli::get_key(&settings, &key)?);
            Ok(())
        }
        ConfigCommand::Set { key, value } => {
            let mut file = cli::load_or_init()?;
            cli::set_key(&mut file, &key, &value)?;
            cli::write_config(&file)?;
            if key == "pin" {
                // Never echo a PIN back to the terminal.
                println!("pin updated");
            } else {
                println!("{key} = {value}");
            }
            Ok(())
        }
        ConfigCommand::Edit => {
            let path = cli::config_path()?;
            cli::ensure_template(&path)?;
            edit(&path)
        }
    }
}

fn edit(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_owned());

    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("vi");

    let status = std::process::Command::new(program)
        .args(parts)
        .arg(path)
        .status()
        .map_err(|error| CliError::runtime(format!("could not run editor '{program}': {error}")))?;

    if status.success() {
        Ok(())
    } else {
        Err(CliError::runtime(format!(
            "editor '{program}' exited with {status}"
        )))
    }
}
