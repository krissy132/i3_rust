//! Clock module for the status bar.

use anyhow::Result;
use chrono::{DateTime, Local, TimeZone};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Clock module displaying time and date.
pub struct ClockModule {
    format: String,
    show_seconds: bool,
    last_update: u64,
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
            last_update: 0,
        }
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

        // Only update once per second if showing seconds, otherwise once per minute
        let min_interval = if self.show_seconds { 1 } else { 60 };
        if now.saturating_sub(self.last_update) < min_interval {
            // Return cached output (but we don't cache, so just format anyway)
        }
        self.last_update = now;

        let datetime: DateTime<Local> = Local
            .timestamp_opt(now as i64, 0)
            .single()
            .unwrap_or_default();
        let text = datetime.format(&self.format).to_string();

        Ok(ModuleOutput {
            text,
            ..Default::default()
        })
    }

    fn config(&self) -> &HashMap<String, Value> {
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }
}
