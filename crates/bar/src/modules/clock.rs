//! Clock module for the status bar.

use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Clock module displaying time and date.
pub struct ClockModule {
    format: String,
    show_seconds: bool,
}

impl ClockModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let format = config
            .config
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("%H:%M | %d.%m.%Y")
            .to_string();
        let show_seconds = config
            .config
            .get("show_seconds")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Self {
            format,
            show_seconds,
        }
    }

    /// Format a timestamp without using `DelayedFormat`'s `Display` impl.
    ///
    /// Chrono's display implementation panics for malformed format strings.
    /// `write_to` reports the same condition as a formatting error instead,
    /// keeping a bad runtime configuration from taking down the bar.
    fn format_timestamp(&self, timestamp: u64) -> Result<String> {
        let datetime: DateTime<Local> = Local
            .timestamp_opt(
                i64::try_from(timestamp).context("clock timestamp is too large")?,
                0,
            )
            .single()
            .context("clock timestamp cannot be represented in the local timezone")?;
        let mut text = String::new();
        datetime
            .format(&self.format)
            .write_to(&mut text)
            .with_context(|| format!("invalid clock format: {:?}", self.format))?;
        Ok(text)
    }
}

impl Module for ClockModule {
    fn name(&self) -> &str {
        "clock"
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let text = self.format_timestamp(now)?;

        Ok(ModuleOutput {
            text,
            ..Default::default()
        })
    }

    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(if self.show_seconds { 1 } else { 60 }))
    }

    /// Wake just after the next visible second/minute boundary instead of
    /// formatting once per second and discarding unchanged output.
    ///
    /// The deadline is derived from the wall clock rather than the previous
    /// deadline, so a late update never shifts the clock boundary forward.
    fn next_refresh(&self, _anchor: Instant) -> Option<Instant> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let period_ms = if self.show_seconds { 1_000 } else { 60_000 };
        let remainder = now.as_millis() % period_ms;
        let until_boundary = period_ms - remainder + 1;
        let delay = Duration::from_millis(u64::try_from(until_boundary).ok()?);
        Instant::now().checked_add(delay)
    }

    fn config(&self) -> &HashMap<String, Value> {
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModuleConfig;

    fn module_with_format(format: &str) -> ClockModule {
        let mut config = HashMap::new();
        config.insert("format".to_string(), Value::String(format.to_string()));
        ClockModule::new(&ModuleConfig {
            name: "clock".to_string(),
            enabled: true,
            config,
        })
    }

    #[test]
    fn invalid_format_returns_an_error_instead_of_panicking() {
        let module = module_with_format("%Q");
        let error = module.format_timestamp(1_700_000_000).unwrap_err();
        assert!(error.to_string().contains("invalid clock format"));
    }

    #[test]
    fn valid_format_is_rendered() {
        let module = module_with_format("%Y");
        let text = module.format_timestamp(1_700_000_000).unwrap();
        assert_eq!(text, "2023");
    }
}
