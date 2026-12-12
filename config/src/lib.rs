use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub auto_approve_requests: bool,
    /// Threads shown per working directory before the rest are collapsed. `0` shows all.
    pub threads_per_directory: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_approve_requests: false,
            threads_per_directory: 5,
        }
    }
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
    let project_dirs = ProjectDirs::from("com", "NikoPit", "t2code")
        .context("could not determine the configuration directory")?;
    Ok(project_dirs.config_dir().join("config.toml"))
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
    fn reads_threads_per_directory() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.threads_per_directory, 5);
        let config: Config = toml::from_str("threads_per_directory = 0").unwrap();
        assert_eq!(config.threads_per_directory, 0);
    }

    #[test]
    fn rejects_unknown_options() {
        assert!(toml::from_str::<Config>("unknown_option = true").is_err());
    }
}
