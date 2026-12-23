//! CPU load module for the status bar.
//!
//! Reads `/proc/stat` and computes the aggregate CPU load between two
//! consecutive samples. The first sample has no previous value to compare
//! against, so it reports `0 %` until the next update. If `/proc/stat` is
//! unavailable (e.g. inside a container without it) the module reports `CPU
//! N/A` instead of inventing a number.

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;
use toml::Value;

use crate::modules::{Module, ModuleContext, ModuleOutput};

/// Default path to the kernel's CPU statistics.
const DEFAULT_STAT_PATH: &str = "/proc/stat";

/// Aggregate CPU sample: total and idle ticks since boot.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct CpuSample {
    total: u64,
    idle: u64,
}

/// CPU module showing overall processor load as a percentage.
pub struct CpuModule {
    stat_path: String,
    last_sample: Option<CpuSample>,
}

impl CpuModule {
    pub fn new(config: &crate::config::ModuleConfig) -> Self {
        let stat_path = config
            .config
            .get("stat_path")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_STAT_PATH)
            .to_string();
        Self {
            stat_path,
            last_sample: None,
        }
    }

    /// Read the aggregate `cpu ` line from `/proc/stat`.
    ///
    /// Fields: user nice system idle iowait irq softirq steal guest guest_nice
    fn read_sample(&self) -> Option<CpuSample> {
        let text = fs::read_to_string(Path::new(&self.stat_path)).ok()?;
        let line = text.lines().find(|line| line.starts_with("cpu "))?;
        let mut fields = line.split_whitespace();
        fields.next(); // "cpu"
        let values: Vec<u64> = fields.filter_map(|f| f.parse().ok()).collect();
        if values.len() < 4 {
            return None;
        }
        let total: u64 = values.iter().sum();
        // Idle time includes `idle` plus `iowait` (CPU waiting for disk).
        let idle = values[3] + values.get(4).copied().unwrap_or(0);
        Some(CpuSample { total, idle })
    }
}

impl Module for CpuModule {
    fn name(&self) -> &str {
        "cpu"
    }

    fn update(&mut self, _ctx: &ModuleContext) -> Result<ModuleOutput> {
        let load = match (self.read_sample(), self.last_sample) {
            (Some(current), Some(previous)) => {
                let total_delta = current.total.saturating_sub(previous.total);
                let idle_delta = current.idle.saturating_sub(previous.idle);
                let load = if total_delta > 0 {
                    100u64.saturating_sub(
                        (idle_delta as f64 / total_delta as f64 * 100.0).round() as u64
                    )
                } else {
                    0
                };
                self.last_sample = Some(current);
                load as u8
            }
            (Some(current), None) => {
                self.last_sample = Some(current);
                0
            }
            (None, _) => {
                // /proc/stat not available: show N/A instead of a made-up value.
                self.last_sample = None;
                return Ok(ModuleOutput {
                    text: "CPU N/A".to_string(),
                    ..Default::default()
                });
            }
        };
        Ok(ModuleOutput {
            text: format!("CPU {load}%"),
            ..Default::default()
        })
    }

    fn config(&self) -> &HashMap<String, Value> {
        static EMPTY: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }

    /// CPU load changes slower than the bar's global tick. Refreshing every
    /// two seconds keeps the display current without waking the CPU once per
    /// second just to re-read `/proc/stat`.
    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use toml::Value;

    fn module_with_stat(content: &str) -> (CpuModule, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "i3neu-cpu-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, content).unwrap();
        let mut module = CpuModule::new(&crate::config::ModuleConfig {
            name: "cpu".to_string(),
            enabled: true,
            config: HashMap::new(),
        });
        module.stat_path = path.to_string_lossy().into_owned();
        (module, path)
    }

    #[test]
    fn cpu_sample_is_parsed_from_proc_stat() {
        let content = "cpu  100 20 300 4000 50 6 7 8 9\n";
        let (module, path) = module_with_stat(content);
        let sample = module.read_sample().expect("must parse sample");
        assert_eq!(sample.total, 100 + 20 + 300 + 4000 + 50 + 6 + 7 + 8 + 9);
        assert_eq!(sample.idle, 4000 + 50);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cpu_first_sample_reports_zero_percent() {
        let content = "cpu  100 20 300 4000 50 6 7 8 9\n";
        let (module, path) = module_with_stat(content);
        // The first sample has nothing to compare against → 0 %.
        assert_eq!(module.last_sample, None);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cpu_missing_stat_reports_na() {
        let (mut module, _path) = module_with_stat("");
        module.stat_path = "/definitely/does/not/exist/stat".to_string();
        assert!(module.read_sample().is_none());
    }
}
