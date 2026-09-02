//! `Persistable` for [`TelemetrySummary`], so a ranking survives a restart.
//!
//! Lifted from `terraphim_orchestrator::control_plane::telemetry_persist`
//! (v1.20.2) with the crate boundary changed. Behind the `persistence`
//! feature: a consumer that only needs the formula should not pull a storage
//! stack in with it.

use async_trait::async_trait;
use terraphim_persistence::{Persistable, Result};

use crate::TelemetrySummary;

const TELEMETRY_SUMMARY_KEY: &str = "telemetry_summary";

#[async_trait]
impl Persistable for TelemetrySummary {
    fn new(key: String) -> Self {
        TelemetrySummary {
            id: if key.is_empty() {
                TELEMETRY_SUMMARY_KEY.to_string()
            } else {
                key
            },
            model_performances: Vec::new(),
            window_secs: 3600,
            exported_at: chrono::Utc::now(),
        }
    }

    async fn save_to_one(&self, profile_name: &str) -> Result<()> {
        self.save_to_profile(profile_name).await
    }

    async fn save(&self) -> Result<()> {
        self.save_to_all().await
    }

    async fn load(&mut self) -> Result<Self> {
        let op = &self.load_config().await?.1;
        let key = self.get_key();
        self.load_from_operator(&key, op).await
    }

    fn get_key(&self) -> String {
        let normalized = self.normalize_key(&self.id);
        format!("{}.json", normalized)
    }
}
