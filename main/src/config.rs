use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub auto_approve_requests: bool,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        toml::from_str(&contents).with_context(|| format!("could not parse {}", path.display()))
    }
}

fn config_path() -> Result<PathBuf> {
    if let Some(config_home) = env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(config_home).join("t2code/config.toml"));
    }

    let home = env::var_os("HOME").context("could not determine the home directory")?;
    Ok(PathBuf::from(home).join(".config/t2code/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_manual_approval() {
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.auto_approve_requests);
    }

    #[test]
    fn reads_auto_approval_setting() {
        let config: Config = toml::from_str("auto_approve_requests = true").unwrap();
        assert!(config.auto_approve_requests);
    }

    #[test]
    fn rejects_unknown_options() {
        assert!(toml::from_str::<Config>("unknown_option = true").is_err());
    }
}
