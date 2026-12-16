//! What owners can configure per app.

use serde::{Deserialize, Serialize};

use crate::db::{Deployment, find_deployment, save_settings};
use crate::error::AppError;
use crate::lifecycle::put_to_sleep;
use crate::state::AppState;

pub const MIN_MEMORY_MB: i32 = 64;
pub const MAX_MEMORY_MB: i32 = 8192;
pub const MIN_START_TIMEOUT_SECS: i32 = 1;
pub const MAX_START_TIMEOUT_SECS: i32 = 300;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct AppSettings {
    pub memory_mb: i32,
    pub start_timeout_secs: i32,
}

/// A change of some settings. The others stay as they are.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct SettingsChange {
    pub memory_mb: Option<i32>,
    pub start_timeout_secs: Option<i32>,
}

impl AppSettings {
    pub fn of(deployment: &Deployment) -> Self {
        Self {
            memory_mb: deployment.memory_mb(),
            start_timeout_secs: deployment.start_timeout_secs,
        }
    }

    /// Pure function: Applies a change. Returns a message for the user if a value is out of range.
    pub fn with(self, change: SettingsChange) -> Result<Self, String> {
        let new = Self {
            memory_mb: change.memory_mb.unwrap_or(self.memory_mb),
            start_timeout_secs: change.start_timeout_secs.unwrap_or(self.start_timeout_secs),
        };
        if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&new.memory_mb) {
            return Err(format!(
                "Memory must be between {MIN_MEMORY_MB} and {MAX_MEMORY_MB} MB"
            ));
        }
        if !(MIN_START_TIMEOUT_SECS..=MAX_START_TIMEOUT_SECS).contains(&new.start_timeout_secs) {
            return Err(format!(
                "The start timeout must be between {MIN_START_TIMEOUT_SECS} and {MAX_START_TIMEOUT_SECS} seconds"
            ));
        }
        Ok(new)
    }
}

/// Stores new settings. An app running with a different amount of memory is put to sleep, so it
/// starts with the new one on its next visit.
pub async fn apply_settings(
    state: &AppState,
    deployment_id: &str,
    settings: AppSettings,
) -> Result<(), AppError> {
    let _lock = state.locks.lock(deployment_id).await;
    let deployment = find_deployment(&state.db, deployment_id)
        .await
        .map_err(|e| AppError(e.to_string()))?
        .ok_or_else(|| AppError("Deployment not found".to_string()))?;
    save_settings(&state.db, deployment_id, settings)
        .await
        .map_err(|e| AppError(e.to_string()))?;
    if deployment.memory_mb() != settings.memory_mb
        && let Some(instance_id) = &deployment.container_id
    {
        put_to_sleep(state, deployment_id, instance_id).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_changes_are_checked_and_leave_the_rest_alone() {
        let current = AppSettings {
            memory_mb: 128,
            start_timeout_secs: 15,
        };
        let change = |memory_mb, start_timeout_secs| {
            current.with(SettingsChange {
                memory_mb,
                start_timeout_secs,
            })
        };
        assert_eq!(change(None, None), Ok(current));
        assert_eq!(change(Some(512), None).unwrap().start_timeout_secs, 15);
        assert_eq!(change(None, Some(60)).unwrap().memory_mb, 128);
        for (memory, timeout) in [
            (Some(63), None),
            (Some(8193), None),
            (Some(-1), None),
            (None, Some(0)),
            (None, Some(301)),
        ] {
            assert!(change(memory, timeout).is_err(), "{memory:?} {timeout:?}");
        }
    }
}
