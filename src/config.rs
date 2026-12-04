use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Local connection defaults. Credential contents stay with the provider tools.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub aws_profile: Option<String>,
    pub aws_cli: Option<String>,
    pub gcp_credentials: Option<PathBuf>,
    pub gcp_project: Option<String>,
    pub azure_cli: Option<String>,
    pub azure_subscription: Option<String>,
    pub nebius_cli: Option<String>,
    pub nebius_profile: Option<String>,
}

impl Config {
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let default = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .map(|root| root.join("spotquote/config.json"));
        match explicit.or(default.as_deref()) {
            Some(path) => Self::read(path, explicit.is_some()),
            None => Ok(Self::default()),
        }
    }

    fn read(path: &Path, required: bool) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid config: {}", path.display())),
            Err(error) if error.kind() == ErrorKind::NotFound && !required => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("cannot read config: {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicitly_missing_config_fails_but_missing_default_is_optional() {
        let path =
            std::env::temp_dir().join(format!("spotquote-missing-{}.json", uuid::Uuid::new_v4()));
        assert!(Config::read(&path, true).is_err());
        assert!(Config::read(&path, false).is_ok());
    }
}
