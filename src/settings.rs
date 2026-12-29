//! App settings live beside the boards and leave the global Codex configuration untouched.

use anyhow::Result;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

pub const MAX_LINEAGE_REFS: usize = 6;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SettingsData {
    /// Passed as `codex exec -m`. Empty keeps whatever the CLI is configured with.
    pub model: String,
    /// Passed as `-c model_reasoning_effort=…`. Empty keeps the CLI's value.
    pub reasoning_effort: String,
    /// Earlier reference images, newest first. Zero keeps only the image being edited.
    pub lineage_refs: usize,
    pub conditioner: bool,
}

impl Default for SettingsData {
    fn default() -> Self {
        Self {
            model: String::new(),
            reasoning_effort: String::new(),
            lineage_refs: 3,
            conditioner: true,
        }
    }
}

impl SettingsData {
    fn sanitize(&mut self) {
        self.model = self.model.trim().to_owned();
        self.reasoning_effort = self.reasoning_effort.trim().to_lowercase();
        // The effort is interpolated into a quoted CLI override.
        if !self
            .reasoning_effort
            .bytes()
            .all(|byte| byte.is_ascii_lowercase())
        {
            self.reasoning_effort.clear();
        }
        self.lineage_refs = self.lineage_refs.min(MAX_LINEAGE_REFS);
    }

    pub fn model_label(&self) -> &str {
        if self.model.is_empty() {
            "CLI default"
        } else {
            &self.model
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    data: Arc<RwLock<SettingsData>>,
    path: Arc<PathBuf>,
}

impl Settings {
    /// Missing or unreadable settings fall back to defaults.
    pub fn load(path: PathBuf) -> Self {
        let mut data = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SettingsData>(&bytes).ok())
            .unwrap_or_default();
        data.sanitize();
        Self {
            data: Arc::new(RwLock::new(data)),
            path: Arc::new(path),
        }
    }

    pub fn get(&self) -> SettingsData {
        self.data.read().clone()
    }

    pub(crate) fn conditioner_enabled(&self) -> bool {
        self.data.read().conditioner && crate::generation::conditioner::enabled()
    }

    /// Save settings synchronously so callers see write errors immediately.
    pub fn update(&self, change: impl FnOnce(&mut SettingsData)) -> Result<()> {
        let snapshot = {
            let mut data = self.data.write();
            change(&mut data);
            data.sanitize();
            data.clone()
        };
        crate::storage::atomic_write(&self.path, &serde_json::to_vec_pretty(&snapshot)?)
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINEAGE_REFS, Settings, SettingsData};

    #[test]
    fn settings_round_trip_through_disk_and_reject_unsafe_effort() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let settings = Settings::load(path.clone());
        assert_eq!(settings.get(), SettingsData::default());

        settings
            .update(|data| {
                data.model = "  gpt-5.1-codex  ".into();
                data.reasoning_effort = "HIGH".into();
                data.lineage_refs = 99;
                data.conditioner = false;
            })
            .unwrap();

        let reloaded = Settings::load(path).get();
        assert_eq!(reloaded.model, "gpt-5.1-codex");
        assert_eq!(reloaded.reasoning_effort, "high");
        assert_eq!(reloaded.lineage_refs, MAX_LINEAGE_REFS);
        assert!(!reloaded.conditioner);

        let settings = Settings::load(directory.path().join("other.json"));
        settings
            .update(|data| data.reasoning_effort = "high\" -c x=\"y".into())
            .unwrap();
        assert!(settings.get().reasoning_effort.is_empty());
    }
}
