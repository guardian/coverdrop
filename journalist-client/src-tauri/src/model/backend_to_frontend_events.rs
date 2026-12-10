use crate::model::backup::BackupAttemptFailureReason;
use journalist_vault::GroupId;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use ts_rs::TS;

#[derive(TS)]
#[ts(export, rename_all = "snake_case")]
enum EventType {
    OutboundQueueLength,
    DeadDropsRemaining,
    JournalistKeysRotated,
    AutomatedBackup,
    ManualBackupRequired,
    BackupContactsMissingKeys,
    GroupChange,
    // a generic alert / notification event
    Alert,
}

impl EventType {
    fn as_str(&self) -> &'static str {
        match self {
            EventType::OutboundQueueLength => "outbound_queue_length",
            EventType::DeadDropsRemaining => "dead_drops_remaining",
            EventType::JournalistKeysRotated => "journalist_keys_rotated",
            EventType::AutomatedBackup => "automated_backup",
            EventType::ManualBackupRequired => "manual_backup_required",
            EventType::BackupContactsMissingKeys => "backup_contacts_missing_keys",
            EventType::GroupChange => "group_change",
            EventType::Alert => "notification",
        }
    }
}

#[derive(TS, Serialize, Clone)]
#[ts(export, rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AlertLevel {
    Warning,
    #[allow(dead_code)]
    Error,
}

#[derive(TS, Serialize, Clone)]
#[ts(export)]
struct AlertPayload {
    level: AlertLevel,
    message: String,
}

pub trait BackendToFrontendEvent {
    fn emit_outbound_queue_length_event(&self, length: i64) -> anyhow::Result<()>;

    fn emit_dead_drops_pull_started(&self) -> anyhow::Result<()>;
    fn emit_dead_drops_remaining_event(&self, count: usize) -> anyhow::Result<()>;
    fn emit_journalist_keys_rotated_event(&self) -> anyhow::Result<()>;
    fn emit_automated_backup_started_event(&self) -> anyhow::Result<()>;
    fn emit_automated_backup_completed_event(&self) -> anyhow::Result<()>;
    fn emit_manual_backup_required_event(
        &self,
        required: Option<BackupAttemptFailureReason>,
    ) -> anyhow::Result<()>;
    /// Tells the frontend that a backup was created with fewer recovery contacts than selected
    /// because some of them have no valid messaging key. The payload is the number of recovery
    /// contacts that did have a valid key.
    fn emit_backup_contacts_missing_keys_event(
        &self,
        num_contacts_with_keys: usize,
    ) -> anyhow::Result<()>;
    fn emit_group_change(&self, group_id: GroupId) -> anyhow::Result<()>;

    fn emit_alert_event(&self, level: AlertLevel, message: &str) -> anyhow::Result<()>;
}

impl BackendToFrontendEvent for AppHandle {
    fn emit_outbound_queue_length_event(&self, length: i64) -> anyhow::Result<()> {
        self.emit(EventType::OutboundQueueLength.as_str(), length)?;
        Ok(())
    }

    fn emit_dead_drops_pull_started(&self) -> anyhow::Result<()> {
        self.emit(EventType::DeadDropsRemaining.as_str(), None::<i32>)?;
        Ok(())
    }

    fn emit_dead_drops_remaining_event(&self, count: usize) -> anyhow::Result<()> {
        self.emit(EventType::DeadDropsRemaining.as_str(), count)?;
        Ok(())
    }

    fn emit_journalist_keys_rotated_event(&self) -> anyhow::Result<()> {
        self.emit(EventType::JournalistKeysRotated.as_str(), None::<i32>)?;
        Ok(())
    }

    fn emit_automated_backup_started_event(&self) -> anyhow::Result<()> {
        self.emit(EventType::AutomatedBackup.as_str(), 1)?;
        Ok(())
    }

    fn emit_automated_backup_completed_event(&self) -> anyhow::Result<()> {
        self.emit(EventType::AutomatedBackup.as_str(), 0)?;
        Ok(())
    }

    fn emit_manual_backup_required_event(
        &self,
        required: Option<BackupAttemptFailureReason>,
    ) -> anyhow::Result<()> {
        self.emit(EventType::ManualBackupRequired.as_str(), required)?;
        Ok(())
    }

    fn emit_backup_contacts_missing_keys_event(
        &self,
        num_contacts_with_keys: usize,
    ) -> anyhow::Result<()> {
        self.emit(
            EventType::BackupContactsMissingKeys.as_str(),
            num_contacts_with_keys,
        )?;
        Ok(())
    }

    fn emit_group_change(&self, group_id: GroupId) -> anyhow::Result<()> {
        self.emit(EventType::GroupChange.as_str(), group_id)?;
        Ok(())
    }

    fn emit_alert_event(&self, level: AlertLevel, message: &str) -> anyhow::Result<()> {
        self.emit(
            EventType::Alert.as_str(),
            AlertPayload {
                level,
                message: message.to_string(),
            },
        )?;
        Ok(())
    }
}
