// Keep in line with common/src/protocol/constants.rs
// It's not currently possible to export constants via ts-rs, so we re-declare them here.
// See https://github.com/Aleph-Alpha/ts-rs/issues/441

// The minimum number of shares required to reconstruct the backup secret. Must be <= N.
import moment from "moment/moment";

export const SECRET_SHARING_K_VALUE = 2;

// The total number of shares to create for the backup secret. Must be >= K.
export const SECRET_SHARING_N_VALUE = 3;

// The number of days a recovery contact's messaging key must remain valid for them to count towards a backup.
// Keep in line with RECOVERY_CONTACT_KEY_MIN_VALIDITY in src-tauri/src/tasks/automated_backups.rs
export const RECOVERY_CONTACT_KEY_MIN_VALIDITY_DAYS = 3;

// Idle timeout duration before soft-locking the vault
export const IDLE_TIMEOUT = moment.duration(1, "hour");
// Duration before idle timeout to show a warning
export const IDLE_WARNING_DURATION = moment.duration(5, "minutes");
