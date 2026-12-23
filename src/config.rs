use std::path::PathBuf;

use anyhow::{Result, anyhow};
use jiff::civil::Time;
use serde::de::Error;
use serde::{Deserialize, Deserializer};
use toml::Table;

use crate::saved::{read_if_present, write_private_file};

const DEFAULT_SETTINGS: &str = r#"# Beller settings. Restart the service after a change:
#   systemctl --user restart beller

# The local port the app listens on. Tailscale Serve makes it reachable from your phone.
port = 8787

# Alerts arrive without sound between these local times. Set both to "" to turn off.
quiet_start = "22:00"
quiet_end = "07:00"
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    port: u16,
    #[serde(deserialize_with = "time_unless_empty")]
    quiet_start: Option<Time>,
    #[serde(deserialize_with = "time_unless_empty")]
    quiet_end: Option<Time>,
}

fn time_unless_empty<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Time>, D::Error> {
    let text = String::deserialize(value)?;
    match text.trim() {
        "" => Ok(None),
        time => Time::strptime("%H:%M", time)
            .map(Some)
            .map_err(|_| D::Error::custom(format!("a time must look like 22:00, got `{text}`"))),
    }
}

#[derive(Clone, Copy)]
pub struct QuietHours {
    start: Time,
    end: Time,
}

impl QuietHours {
    pub fn include(&self, now: Time) -> bool {
        if self.start <= self.end {
            (self.start..self.end).contains(&now)
        } else {
            let loud_hours = self.end..self.start;
            !loud_hours.contains(&now)
        }
    }
}

pub struct Config {
    pub port: u16,
    pub quiet_hours: Option<QuietHours>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        let text = match read_if_present(&path)? {
            Some(text) => text,
            None => {
                write_private_file(&path, DEFAULT_SETTINGS)?;
                DEFAULT_SETTINGS.to_owned()
            }
        };
        Self::parse(&text).map_err(|error| anyhow!("invalid {}: {error}", path.display()))
    }

    fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let mut settings: Table = DEFAULT_SETTINGS.parse()?;
        settings.extend(text.parse::<Table>()?);
        let Settings {
            port,
            quiet_start,
            quiet_end,
        } = settings.try_into()?;
        Ok(Self {
            port,
            quiet_hours: quiet_start
                .zip(quiet_end)
                .map(|(start, end)| QuietHours { start, end }),
        })
    }
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
}

pub fn config_path() -> PathBuf {
    home().join(".config/beller/config.toml")
}

fn state_dir() -> PathBuf {
    home().join(".local/state/beller")
}

pub fn phones_path() -> PathBuf {
    state_dir().join("phones.json")
}

pub fn alerts_path() -> PathBuf {
    state_dir().join("alerts.json")
}
