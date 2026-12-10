use common::api::models::journalist_id::JournalistIdentity;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct BackupChecks {
    pub is_backup_volume_mounted: bool,
    pub is_encrypted: bool,
    pub maybe_existing_backups: Option<Vec<String>>,
}

#[derive(Clone, Serialize, Debug, PartialEq, TS)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[ts(export)]
pub enum BackupAttemptFailureReason {
    VaultTooLarge,
    InsufficientRecoveryContactsSelected,
    InsufficientRecoveryContactsWithValidKeys,
    S3,
    Unknown,
}

/// Whether a journalist's latest messaging key makes them usable as a recovery contact.
#[derive(Clone, Copy, Serialize, Debug, PartialEq, TS)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[ts(export)]
pub enum RecoveryContactStatus {
    /// The latest messaging key is valid for more than the minimum validity period (3 days).
    Active,
    /// There is no messaging key, or the latest one expires within the minimum validity period.
    Inactive,
}

#[derive(Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct BackupContactCandidateStatus {
    pub journalist_id: JournalistIdentity,
    pub status: RecoveryContactStatus,
}
