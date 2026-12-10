use crate::api::api_client::ApiClient;
use crate::api::models::journalist_id::JournalistIdentity;
use crate::backup::constants::BACKUP_BUCKET_NAME_PREFIX;
use crate::backup::constants::{S3_META_BACKUP_DATA_SIGNATURE, S3_META_SIGNED_WITH};
use crate::backup::forms::retrieve_upload_url::RetrieveUploadUrlWithMetadataForm;
use crate::backup::roles::BackupMsg;
use crate::clap::Stage;
use crate::clients::new_reqwest_client_with_timeout;
use crate::crypto::keys::encryption::{SignedEncryptionKeyPair, SignedPublicEncryptionKey};
use crate::crypto::keys::signing::{SignedPublicSigningKey, SignedSigningKeyPair};
use crate::crypto::{
    AnonymousBox, GeneralSecretSharing, SecretBox, SecretSharingScheme, SecretSharingSecret,
    SecretSharingShare, ShareCount, SingleShareSecretSharing,
};
use crate::padded_byte_vector::SteppingPaddedByteVector;
pub use crate::protocol::backup_data::WrappedSecretShare;
use crate::protocol::backup_data::{
    journalist_vault_backup_aad, legacy_threshold_k, BackupData, BackupDataWithSignature,
    BackupEncryptedPaddedVault, BackupEncryptedSecretShare, ContactShare, EncryptedSecretShare,
    EncryptedShareForRecipient, ReturnedShare, VerifiedBackupData,
};
use crate::protocol::roles::{JournalistId, JournalistMessaging};
use crate::Error;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::time::Duration;

pub fn get_backup_bucket_name(stage: &Stage) -> String {
    format!("{}{}", BACKUP_BUCKET_NAME_PREFIX, stage.as_clap_str())
}

/// A recovery contact for a Sentinel backup, consisting of their identity and latest messaging key.
#[derive(Clone, Debug)]
pub struct RecoveryContact {
    pub identity: JournalistIdentity,
    pub latest_messaging_key: SignedPublicEncryptionKey<JournalistMessaging>,
}

/// Runs on the journalist's device to create a Sentinel backup. It encrypts the provided
/// `encrypted_vault` (which is always encrypted on disk) under a fresh ephemeral symmetric key,
/// splits that key into `n` shares using a (k,n) secret sharing scheme, encrypts each share
/// under a recovery contact's latest messaging key, and then wraps each encrypted share under
/// the backup admin's encryption key. The resulting backup data is signed using the journalist's
/// identity key and returned.
///
/// `k` must be at least 1.
/// `n` is determined by the number of provided recovery contacts, and must be at least `k`.
pub fn sentinel_create_backup(
    encrypted_vault: Vec<u8>,
    journalist_identity: JournalistIdentity,
    journalist_identity_key: SignedSigningKeyPair<JournalistId>,
    backup_admin_encryption_key: SignedPublicEncryptionKey<BackupMsg>,
    recovery_contacts: Vec<RecoveryContact>,
    k: ShareCount,
    now: DateTime<Utc>,
) -> anyhow::Result<VerifiedBackupData> {
    let n = recovery_contacts.len();

    // Cast `n` to ShareCount
    let n = ShareCount::try_from(n).map_err(|e| {
        anyhow::anyhow!(
            "Number of recovery contacts (n={}) exceeds maximum allowed: {}",
            n,
            e
        )
    })?;

    if k < 1 {
        return Err(anyhow::anyhow!(
            "The backup protocol requires k >= 1, but got k={k}"
        ));
    }

    if n < k {
        return Err(anyhow::anyhow!(
            "Cannot create backup with {n} recovery contacts, at least {k} are required"
        ));
    }

    // Ephemeral symmetric key that encrypts the vault (and then gets split into shares)
    let sk = SecretSharingSecret::generate()?;

    // Pad the vault to hide its precise size and encrypt under the ephemeral key `sk`. The owner
    // is bound as associated data, so the vault cannot be restored under another identity.
    let padded_encrypted_vault = SteppingPaddedByteVector::new(encrypted_vault)
        .map_err(|e| anyhow::anyhow!("Failed to pad encrypted vault: {}", e))?;
    let aad = &journalist_vault_backup_aad(&journalist_identity);
    let backup_encrypted_padded_vault =
        SecretBox::encrypt(sk.as_bytes().into(), aad, padded_encrypted_vault)
            .map_err(|e| anyhow::anyhow!("Failed to encrypt padded vault: {}", e))?;

    // Split the ephemeral key into shares based on k
    let shares = if k == 1 {
        SingleShareSecretSharing::split(sk, k, n)?
    } else {
        // k > 1: use GeneralSecretSharing
        GeneralSecretSharing::split(sk, k, n)?
    };

    // Encrypt each share under a recovery contact's messaging key; for this, zip them together
    if shares.len() != recovery_contacts.len() {
        return Err(anyhow::anyhow!(
            "Number of shares ({}) does not match number of recovery contacts ({})",
            shares.len(),
            recovery_contacts.len()
        ));
    }
    let encrypted_shares: Vec<EncryptedSecretShare> = shares
        .into_iter()
        .zip(recovery_contacts.clone())
        .map(|(share, contact)| {
            let key = contact.latest_messaging_key.to_public_encryption_key();
            AnonymousBox::encrypt(&key, ContactShare::new(share)).context("Failed to encrypt share")
        })
        .collect::<Result<Vec<_>, _>>()?;

    // Encrypt each share under the backup admin encryption key together with the identity of the
    // recovery contact. The identity is inside the encrypted payload so untrusted cloud storage learns
    // how many recovery contacts there are, but not who they are.
    let wrapped_encrypted_shares: Vec<BackupEncryptedSecretShare> = encrypted_shares
        .into_iter()
        .zip(recovery_contacts)
        .map(|(encrypted_share, contact)| {
            let key = backup_admin_encryption_key
                .clone()
                .to_public_encryption_key();
            let encrypted_share_for_recipient =
                EncryptedShareForRecipient::new(contact.identity, encrypted_share);
            AnonymousBox::encrypt(&key, encrypted_share_for_recipient.serialize())
                .context("Failed to wrap encrypted share")
        })
        .collect::<Result<Vec<_>, _>>()?;

    // Create the backup data and sign it
    let backup_data = BackupData {
        journalist_identity,
        backup_encrypted_padded_vault,
        wrapped_encrypted_shares,
        threshold_k: k,
        created_at: now,
    };
    let backup_data_with_signature = backup_data
        .to_backup_data_with_signature(&journalist_identity_key)
        .context("Failed to generate backup data")?;
    let verified_backup_data = backup_data_with_signature
        .to_verified(journalist_identity_key.public_key(), now)
        .context("Failed to freshly-created verify backup data")?;

    Ok(verified_backup_data)
}

/// Runs on the journalist's device to request a presigned S3 upload URL from the API
/// then upload verified backup data to S3.
pub async fn sentinel_put_backup_data_to_s3(
    api_client: &ApiClient,
    journalist_signing_key_pair: &SignedSigningKeyPair<JournalistId>,
    verified_backup_data: VerifiedBackupData,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let backup_url_form = RetrieveUploadUrlWithMetadataForm::new(
        verified_backup_data.backup_data_signature.clone(),
        journalist_signing_key_pair,
        now,
    )?;

    let presigned_upload_url = api_client
        .backup_retrieve_upload_url(backup_url_form)
        .await?;

    tracing::info!("Got presigned S3 URL from API");

    // Upload the backup data to the presigned URL.
    // The body is the raw backup_data_bytes (CBOR-encoded BackupData). The signature and
    // signing key are stored as S3 object metadata so the full BackupDataWithSignature can
    // be reconstructed on download without JSON-serializing the large byte payload.
    // TODO consider passing in a reqwest client from the caller
    // Override the default timeout to allow for large uploads
    let client = new_reqwest_client_with_timeout(Duration::from_mins(3));

    let backup_data_bytes = verified_backup_data.backup_data_bytes.as_bytes().to_vec();

    client
        .put(presigned_upload_url)
        .header("content-type", "application/cbor")
        .header(
            format!("x-amz-meta-{}", S3_META_BACKUP_DATA_SIGNATURE),
            serde_json::to_string(&verified_backup_data.backup_data_signature)
                .context("serialize backup_data_signature")?,
        )
        .header(
            format!("x-amz-meta-{}", S3_META_SIGNED_WITH),
            serde_json::to_string(&verified_backup_data.signed_with.to_untrusted())
                .context("serialize signed_with")?,
        )
        .body(backup_data_bytes)
        .send()
        .await
        .context("PUT data to S3")?
        .error_for_status()
        .context("S3 rejected the backup upload")?;

    Ok(())
}

/// An encrypted secret share with the identity of the journalist it is encrypted for.
pub type EncryptedSecretShareWithRecipient = (JournalistIdentity, EncryptedSecretShare);

/// The initial state during the recovery process after the backup admin has retrieved the
/// backup data and has unwrapped the encrypted shares.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BackupRestorationInProgress {
    pub journalist_identity: JournalistIdentity,
    /// The creation time from the signed backup data. It is authenticated, but cannot on its own
    /// prove that this is the latest backup, so the admin must confirm it looks right.
    pub backup_created_at: DateTime<Utc>,
    #[serde(with = "BackupEncryptedPaddedVault")]
    backup_encrypted_padded_vault: BackupEncryptedPaddedVault,
    pub encrypted_shares: Vec<EncryptedSecretShareWithRecipient>,
    /// The number of shares required to restore the backup, taken from the signed backup data.
    #[serde(default = "legacy_threshold_k")]
    pub threshold_k: ShareCount,
}

/// Runs on the backup admin's device to initiate the restoration of a Sentinel backup. It
/// verifies the provided signed backup data using the journalist's identity public key, unwraps
/// the encrypted shares using the backup admin's encryption key pair, and returns the initial
/// state for the restoration process.
///
/// The integrating application should store the `BackupRestorationInProgress` state on
/// disk and distribute the `encrypted_shares` to the recovery contacts, asking them to
/// attempt to decrypt them using their messaging keys (see
/// `sentinel_restore_try_unwrap_share_step`).
pub fn coverup_initiate_restore_step(
    expected_identity: JournalistIdentity,
    signed_backup_data: BackupDataWithSignature,
    journalist_identity_public_key: &SignedPublicSigningKey<JournalistId>,
    backup_admin_encryption_key_pairs: &[SignedEncryptionKeyPair<BackupMsg>],
    now: DateTime<Utc>,
) -> anyhow::Result<BackupRestorationInProgress> {
    // Retrieve and verify the backup data
    let verified_backup_data = signed_backup_data
        .to_verified(journalist_identity_public_key, now)
        .context("Failed to verify backup data signature")?;
    let backup_data = verified_backup_data.backup_data()?;

    if backup_data.journalist_identity != expected_identity {
        return Err(anyhow::anyhow!(
            "The backup's journalist identity does not match the provided identity"
        ));
    }

    // Remove the outer layer of encryption from the shares, which also reveals the recipient
    // identities. Entries that none of the admin keys can open are skipped, but an entry that
    // opens and is malformed is an error.
    let mut unwrapped_encrypted_shares: Vec<EncryptedSecretShareWithRecipient> = Vec::new();
    let total_wrapped_shares = backup_data.wrapped_encrypted_shares.len();
    for (index, wrapped_share) in backup_data.wrapped_encrypted_shares.iter().enumerate() {
        let share_number = index + 1;
        let decrypted =
            try_decrypt_wrapped_encrypted_share(wrapped_share, backup_admin_encryption_key_pairs)
                .with_context(|| {
                format!("Malformed wrapped share {share_number} of {total_wrapped_shares}")
            })?;

        match decrypted {
            Some(encrypted_share_for_recipient) => {
                unwrapped_encrypted_shares.push((
                    encrypted_share_for_recipient.recipient().clone(),
                    encrypted_share_for_recipient.encrypted_share().clone(),
                ));
            }
            None => tracing::warn!(
                "Skipping wrapped share {} of {}: none of the backup admin keys could decrypt it",
                share_number,
                total_wrapped_shares
            ),
        }
    }

    if unwrapped_encrypted_shares.is_empty() {
        return Err(anyhow::anyhow!(
            "No encrypted shares found in the backup data"
        ));
    }

    let backup_state = BackupRestorationInProgress {
        journalist_identity: backup_data.journalist_identity,
        backup_created_at: backup_data.created_at,
        backup_encrypted_padded_vault: backup_data.backup_encrypted_padded_vault,
        encrypted_shares: unwrapped_encrypted_shares,
        threshold_k: backup_data.threshold_k,
    };
    Ok(backup_state)
}

/// Tries to open a wrapped share with each of the provided keys. Returns `Ok(None)` if none of
/// the keys can open it and an error if a key opens it but the content is not a valid
/// recipient-tagged share.
fn try_decrypt_wrapped_encrypted_share(
    wrapped_encrypted_share: &BackupEncryptedSecretShare,
    backup_msg_key_pairs: &[SignedEncryptionKeyPair<BackupMsg>],
) -> anyhow::Result<Option<EncryptedShareForRecipient>> {
    for key_pair in backup_msg_key_pairs.iter() {
        match AnonymousBox::decrypt(key_pair, wrapped_encrypted_share) {
            Ok(serialized) => return Ok(Some(serialized.to_encrypted_share_for_recipient()?)),
            Err(Error::FailedToDecrypt) => continue,
            Err(e) => return Err(anyhow::anyhow!("Failed to unwrap share: {}", e)),
        }
    }

    Ok(None) // None of the provided keys could decrypt the share
}

/// Runs on a recovery contact's device to attempt to decrypt the provided `encrypted_share`
/// using their own messaging key pairs. If successful, the decrypted share is then wrapped under
/// the backup admin's encryption key for transport back to them.
/// If none of the provided keys can decrypt the share, `Ok(None)` is returned.
///
/// The decrypted plaintext must carry the backup secret share label. If a key opens the box but
/// the label is missing, this returns an error instead of trying further keys.
pub fn sentinel_restore_try_unwrap_and_wrap_share_step(
    encrypted_share: EncryptedSecretShare,
    recovery_contact_messaging_key_pairs: Vec<SignedEncryptionKeyPair<JournalistMessaging>>,
    backup_admin_encryption_key: SignedPublicEncryptionKey<BackupMsg>,
) -> anyhow::Result<Option<WrappedSecretShare>> {
    let admin_key = backup_admin_encryption_key.to_public_encryption_key();
    for key_pair in recovery_contact_messaging_key_pairs.iter() {
        match AnonymousBox::decrypt(key_pair, &encrypted_share) {
            Ok(contact_share) => {
                // Encrypt under the backup admin's key for transport back to them
                let returned_share = ReturnedShare::new(contact_share.share()?);
                let wrapped_share = AnonymousBox::encrypt(&admin_key, returned_share)
                    .map_err(|e| anyhow::anyhow!("Failed to wrap decrypted share: {}", e))?;
                return Ok(Some(wrapped_share));
            }
            Err(Error::FailedToDecrypt) => continue,
            Err(Error::SecretShareLabelInvalid) => {
                return Err(anyhow::Error::new(Error::SecretShareLabelInvalid)
                    .context("Not a journalist vault backup secret share. Aborting."));
            }
            Err(e) => return Err(anyhow::anyhow!("Failed to unwrap share: {}", e)),
        }
    }

    Ok(None) // None of the provided keys could decrypt the share
}

/// Runs on the backup admin's device to complete the restoration of a Sentinel backup. It
/// attempts to decrypt the provided `wrapped_shares` using their encryption key pair, combines
/// the resulting shares to reconstruct the ephemeral symmetric key, and then decrypts the
/// backup vault.
///
/// The integrating application should have previously stored the `BackupRestorationInProgress`
/// state on disk after calling `coverup_initiate_restore_step`, and should provide it here.
/// If successful, the encrypted vault is returned and can be persisted on disk.
pub fn coverup_finish_restore_step(
    backup_state: BackupRestorationInProgress,
    wrapped_shares: Vec<WrappedSecretShare>,
    backup_admin_encryption_key_pairs: &[SignedEncryptionKeyPair<BackupMsg>],
) -> anyhow::Result<Vec<u8>> {
    // The threshold was signed by the journalist as part of the backup data
    let k = backup_state.threshold_k;
    if wrapped_shares.is_empty() {
        return Err(anyhow::anyhow!("No wrapped shares provided"));
    }

    if k < 1 {
        return Err(anyhow::anyhow!(
            "The backup protocol requires k >= 1, but got k={k}"
        ));
    }

    // Unwrap the shares using the backup admin's encryption key pair. A share that no key can
    // open is skipped, but one that opens without the expected label is an error.
    let mut unwrapped_shares: Vec<SecretSharingShare> = Vec::new();
    for (index, wrapped_share) in wrapped_shares.iter().enumerate() {
        match try_decrypt_wrapped_share(wrapped_share, backup_admin_encryption_key_pairs)? {
            Some(share) => unwrapped_shares.push(share),
            None => tracing::warn!(
                "Skipping wrapped share {} of {}: none of the backup admin keys could decrypt it",
                index + 1,
                wrapped_shares.len()
            ),
        }
    }

    if unwrapped_shares.len() < k as usize {
        return Err(anyhow::anyhow!(
            "Not enough unwrapped shares available: got {}, need {}",
            unwrapped_shares.len(),
            k
        ));
    }

    // Combine the shares to reconstruct the ephemeral symmetric key based on k
    let sk = if k == 1 {
        SingleShareSecretSharing::combine(unwrapped_shares, k)
            .map_err(|e| anyhow::anyhow!("Failed to combine shares: {}", e))?
    } else {
        // k > 1: use GeneralSecretSharing
        GeneralSecretSharing::combine(unwrapped_shares, k)
            .map_err(|e| anyhow::anyhow!("Failed to combine shares: {}", e))?
    };

    // Decrypt the padded vault using the reconstructed key. The owner is part of the associated
    // data, so this also fails if the vault was created for a different journalist or with a
    // different backup format version.
    let aad = journalist_vault_backup_aad(&backup_state.journalist_identity);
    let padded_encrypted_vault = SecretBox::decrypt(
        sk.as_bytes().into(),
        &aad,
        backup_state.backup_encrypted_padded_vault,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "Failed to decrypt padded vault (wrong shares, a vault that belongs to a different journalist, or an unsupported backup format version): {}",
            e
        )
    })?;

    // Remove the padding to retrieve the original encrypted vault
    let encrypted_vault = padded_encrypted_vault
        .into_unpadded()
        .map_err(|e| anyhow::anyhow!("Failed to unpad decrypted vault: {}", e))?;

    Ok(encrypted_vault)
}

fn try_decrypt_wrapped_share(
    wrapped_share: &WrappedSecretShare,
    backup_msg_key_pairs: &[SignedEncryptionKeyPair<BackupMsg>],
) -> anyhow::Result<Option<SecretSharingShare>> {
    for key_pair in backup_msg_key_pairs.iter() {
        match AnonymousBox::decrypt(key_pair, wrapped_share) {
            Ok(returned_share) => return Ok(Some(returned_share.share()?)),
            Err(Error::FailedToDecrypt) => continue,
            Err(e) => return Err(anyhow::anyhow!("Failed to unwrap returned share: {}", e)),
        }
    }

    Ok(None) // None of the provided keys could decrypt the share
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::journalist_id::JournalistIdentity;
    use crate::crypto::keys::encryption::{SignedEncryptionKeyPair, UnsignedEncryptionKeyPair};
    use crate::crypto::keys::signing::UnsignedSigningKeyPair;
    use crate::crypto::Encryptable;
    use crate::protocol::roles::{JournalistId, JournalistMessaging, JournalistProvisioning};
    use crate::time::now;

    fn create_test_journalist_identity(identifier: String) -> anyhow::Result<JournalistIdentity> {
        JournalistIdentity::new(identifier.as_str()).map_err(|e| anyhow::anyhow!(e))
    }

    fn create_test_journalist_signing_key_pair() -> SignedSigningKeyPair<JournalistId> {
        let unsigned_pair = UnsignedSigningKeyPair::generate();
        let not_valid_after = now() + chrono::Duration::days(30);
        // self-signed for testing
        unsigned_pair.clone().to_signed_key_pair_with_identity(
            &unsigned_pair,
            not_valid_after,
            &JournalistIdentity::new("journalist_123").unwrap(),
        )
    }

    fn create_test_journalist_messaging_key_pair(
        signed_signing_key_pair: &SignedSigningKeyPair<JournalistId>,
    ) -> SignedEncryptionKeyPair<JournalistMessaging> {
        let unsigned_pair = UnsignedEncryptionKeyPair::generate();
        let not_valid_after = now() + chrono::Duration::days(30);
        unsigned_pair.to_signed_key_pair(signed_signing_key_pair, not_valid_after)
    }

    fn create_test_journalist(
        identifier: String,
    ) -> anyhow::Result<(
        JournalistIdentity,
        SignedSigningKeyPair<JournalistId>,
        SignedEncryptionKeyPair<JournalistMessaging>,
    )> {
        let identity = create_test_journalist_identity(identifier)?;
        let signing_key_pair = create_test_journalist_signing_key_pair();
        let messaging_key_pair = create_test_journalist_messaging_key_pair(&signing_key_pair);
        Ok((identity, signing_key_pair, messaging_key_pair))
    }

    fn create_test_backup_admin_encryption_key_pair() -> SignedEncryptionKeyPair<BackupMsg> {
        let unsigned_signing_pair: UnsignedSigningKeyPair<JournalistProvisioning> =
            UnsignedSigningKeyPair::generate();
        let not_valid_after = now() + chrono::Duration::days(30);
        // self-signed for testing
        let signed_signing_key_pair = unsigned_signing_pair
            .clone()
            .to_signed_key_pair(&unsigned_signing_pair, not_valid_after);
        let unsigned_encryption_pair = UnsignedEncryptionKeyPair::generate();
        let not_valid_after = now() + chrono::Duration::days(30);

        unsigned_encryption_pair.to_signed_key_pair(&signed_signing_key_pair, not_valid_after)
    }

    fn create_test_vault_data() -> Vec<u8> {
        b"test encrypted vault data".to_vec()
    }

    #[test]
    fn test_round_trip_backup_and_restore_k1() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        // Create recovery contact
        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Step 1: Create backup
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault.clone(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1, // k=1
            now(),
        )
        .expect("Failed to create backup");

        // Step 2: Initiate restore
        let backup_state = coverup_initiate_restore_step(
            journalist_identity.clone(),
            signed_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )
        .expect("Failed to initiate restore");

        // Step 3: Recovery contact unwraps share
        let encrypted_share_for_contact = &backup_state.encrypted_shares[0].1;

        let wrapped_share = sentinel_restore_try_unwrap_and_wrap_share_step(
            encrypted_share_for_contact.clone(),
            vec![recovery_contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share")
        .expect("No share could be unwrapped");

        // Step 4: Complete restore
        let restored_vault = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share],
            &[backup_admin_encryption_pair],
        )
        .expect("Failed to finish restore");

        // Verify the round-trip worked
        assert_eq!(encrypted_vault, restored_vault);

        Ok(())
    }

    #[test]
    fn test_recovery_contact_identities_are_hidden_from_backup_data() -> anyhow::Result<()> {
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();

        // Recovery contacts with identities of very different lengths
        let contact_ids = ["rc1", "a_much_longer_recovery_contact_identity"];
        let recovery_contacts = contact_ids
            .iter()
            .map(|id| {
                let (identity, _, messaging_pair) = create_test_journalist(id.to_string())?;
                Ok(RecoveryContact {
                    identity,
                    latest_messaging_key: messaging_pair.public_key().clone(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let verified_backup_data = sentinel_create_backup(
            create_test_vault_data(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            recovery_contacts,
            1,
            now(),
        )?;

        // The server only learns the number of recovery contacts: all entries have the same
        // length and the serialized backup data does not contain any of the identities
        let backup_data = verified_backup_data.backup_data()?;
        assert_eq!(backup_data.wrapped_encrypted_shares.len(), 2);
        assert_eq!(
            backup_data.wrapped_encrypted_shares[0].as_bytes().len(),
            backup_data.wrapped_encrypted_shares[1].as_bytes().len()
        );
        let serialized = verified_backup_data.backup_data_bytes.as_bytes();
        for id in contact_ids {
            assert!(
                !serialized.windows(id.len()).any(|w| w == id.as_bytes()),
                "Serialized backup data leaks recovery contact {id}"
            );
        }

        // The admin learns the identities after unwrapping
        let backup_state = coverup_initiate_restore_step(
            journalist_identity,
            verified_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )?;
        let restored_ids = backup_state
            .encrypted_shares
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>();
        assert_eq!(restored_ids, contact_ids);

        Ok(())
    }

    #[test]
    fn test_malformed_wrapped_share_plaintext_fails_restore() -> anyhow::Result<()> {
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };
        let signed_backup_data = sentinel_create_backup(
            create_test_vault_data(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )?;

        // A correctly encrypted wrapped share whose plaintext is not a recipient-tagged share,
        // e.g. the layout used before recipients were moved inside the encrypted payload
        let admin_pk = backup_admin_encryption_pair
            .public_key()
            .clone()
            .to_public_encryption_key();
        let old_layout_plaintext: Vec<u8> = vec![7; 64];
        let malformed: AnonymousBox<Vec<u8>> =
            AnonymousBox::encrypt(&admin_pk, old_layout_plaintext)?;

        let mut backup_data = signed_backup_data.backup_data()?;
        backup_data.wrapped_encrypted_shares[0] =
            AnonymousBox::from_vec_unchecked(malformed.as_bytes().clone());
        let signed_backup_data =
            backup_data.to_backup_data_with_signature(&journalist_signing_pair)?;

        let result = coverup_initiate_restore_step(
            journalist_identity,
            signed_backup_data,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        );
        assert!(result.is_err(), "Malformed wrapped share must be rejected");

        Ok(())
    }

    #[test]
    fn test_tampered_wrapped_encrypted_secret_shares_fail() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        // Tamper with the wrapped encrypted secret shares; for this first deserialize
        // the backup data, modify it, and then serialize it back
        let mut backup_data = signed_backup_data.backup_data()?;
        let first_share = &backup_data.wrapped_encrypted_shares[0];
        let first_share_bytes = &mut first_share.as_bytes().to_vec();
        first_share_bytes[0] ^= 0x01; // Flip a bit to simulate tampering
        backup_data.wrapped_encrypted_shares[0] =
            AnonymousBox::from_vec_unchecked(first_share_bytes.clone());

        // Re-pack and re-sign the tampered data
        let signed_backup_data =
            backup_data.to_backup_data_with_signature(&journalist_signing_pair)?;

        // Attempt to restore - should fail during initiation
        let result = coverup_initiate_restore_step(
            journalist_identity,
            signed_backup_data,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        );

        assert!(
            result.is_err(),
            "Restore should fail with tampered wrapped shares"
        );

        Ok(())
    }

    #[test]
    fn test_different_backup_admin_key_fails() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let different_backup_admin_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup with original admin key
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        // Attempt to restore with different admin key - should fail
        let result = coverup_initiate_restore_step(
            journalist_identity,
            signed_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            &[different_backup_admin_pair], // Different key!
            now(),
        );

        assert!(
            result.is_err(),
            "Restore should fail with different backup admin key"
        );

        Ok(())
    }

    #[test]
    fn test_tampered_signed_backup_data_fails() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup
        let verified_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        // Tamper with the encrypted vault
        let mut backup_data = verified_backup_data.backup_data()?;
        let backup_encrypted_vault_bytes = &mut backup_data
            .backup_encrypted_padded_vault
            .as_bytes()
            .to_vec();
        backup_encrypted_vault_bytes[0] ^= 0x01; // Flip a bit to simulate tampering
        backup_data.backup_encrypted_padded_vault =
            SecretBox::from_vec_unchecked(backup_encrypted_vault_bytes.clone());

        // Re-pack, but do not resign
        let tampered_backup_data_with_signature = BackupDataWithSignature::new(
            backup_data.to_bytes()?,
            verified_backup_data.backup_data_signature.clone(),
            verified_backup_data.signed_with.to_untrusted(),
        )?;

        // Attempt to restore - should fail during signature verification
        let result = coverup_initiate_restore_step(
            journalist_identity,
            tampered_backup_data_with_signature,
            journalist_signing_pair.public_key(),
            &[backup_admin_encryption_pair],
            now(),
        );

        assert!(
            result.is_err(),
            "Restore should fail with tampered signed backup data"
        );

        Ok(())
    }

    #[test]
    fn test_tampered_encrypted_vault_fails() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup
        let verified_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        // Tamper with the encrypted vault
        let mut backup_data = verified_backup_data.backup_data()?;
        let backup_encrypted_vault_bytes = &mut backup_data
            .backup_encrypted_padded_vault
            .as_bytes()
            .to_vec();
        backup_encrypted_vault_bytes[0] ^= 0x01; // Flip a bit to simulate tampering
        backup_data.backup_encrypted_padded_vault =
            SecretBox::from_vec_unchecked(backup_encrypted_vault_bytes.clone());

        // Re-pack and re-sign the tampered data
        let signed_backup_data =
            backup_data.to_backup_data_with_signature(&journalist_signing_pair)?;

        // Initiate restore (should succeed since signature is valid)
        let backup_state = coverup_initiate_restore_step(
            journalist_identity,
            signed_backup_data,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )
        .expect("Failed to initiate restore");

        // Recovery contact unwraps share
        let encrypted_share_for_contact = &backup_state.encrypted_shares[0].1;
        let wrapped_share = sentinel_restore_try_unwrap_and_wrap_share_step(
            encrypted_share_for_contact.clone(),
            vec![recovery_contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share")
        .expect("No share could be unwrapped");

        // Complete restore - should fail during vault decryption
        let result = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share],
            &[backup_admin_encryption_pair],
        );

        assert!(
            result.is_err(),
            "Restore should fail with tampered encrypted vault"
        );

        Ok(())
    }

    #[test]
    fn test_tampered_wrapped_secret_shares_before_final_step_fails() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup and initiate restore
        let verified_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        let backup_state = coverup_initiate_restore_step(
            journalist_identity,
            verified_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )
        .expect("Failed to initiate restore");

        // Recovery contact unwraps share
        let encrypted_share_for_contact = &backup_state.encrypted_shares[0].1;
        let wrapped_share = sentinel_restore_try_unwrap_and_wrap_share_step(
            encrypted_share_for_contact.clone(),
            vec![recovery_contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share")
        .expect("No share could be unwrapped");

        // Tamper with the wrapped share before final step
        let wrapped_share_bytes = &mut wrapped_share.as_bytes().to_vec();
        wrapped_share_bytes[0] ^= 0x01; // Flip a bit to simulate tampering
        let wrapped_share = AnonymousBox::from_vec_unchecked(wrapped_share_bytes.clone());

        // Complete restore - should fail during share unwrapping
        let result = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share],
            &[backup_admin_encryption_pair],
        );

        assert!(
            result.is_err(),
            "Restore should fail with tampered wrapped shares"
        );

        Ok(())
    }

    /// An attacker puts another journalist's vault and shares into a `BackupData` under their own
    /// identity and signs it with their own key. Every check up to the vault decryption passes,
    /// but the vault is bound to its owner, so the restore must fail.
    #[test]
    fn test_spliced_backup_of_other_journalist_cannot_be_restored() -> anyhow::Result<()> {
        let (alice_identity, alice_signing_pair, _) = create_test_journalist("alice".to_string())?;
        let (mallory_identity, mallory_signing_pair, _) =
            create_test_journalist("mallory".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        let alice_backup = sentinel_create_backup(
            create_test_vault_data(),
            alice_identity,
            alice_signing_pair,
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )?;

        let mut spliced_backup_data = alice_backup.backup_data()?;
        spliced_backup_data.journalist_identity = mallory_identity.clone();
        let spliced_backup = spliced_backup_data
            .to_backup_data_with_signature(&mallory_signing_pair)?
            .to_verified(mallory_signing_pair.public_key(), now())?;

        // The envelope is valid for Mallory, so the initiation succeeds
        let backup_state = coverup_initiate_restore_step(
            mallory_identity,
            spliced_backup.to_unverified()?,
            mallory_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )?;

        let wrapped_share = sentinel_restore_try_unwrap_and_wrap_share_step(
            backup_state.encrypted_shares[0].1.clone(),
            vec![recovery_contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )?
        .expect("No share could be unwrapped");

        let result = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share],
            std::slice::from_ref(&backup_admin_encryption_pair),
        );

        let error = result.expect_err("Restoring a spliced backup must fail");
        assert!(
            error.to_string().contains("Failed to decrypt padded vault"),
            "Unexpected error: {error}"
        );

        Ok(())
    }

    #[test]
    fn test_journalist_identity_verification() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let different_identity =
            create_test_journalist_identity("different-journalist".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (recovery_contact_identity, _, recovery_contact_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let encrypted_vault = create_test_vault_data();

        let recovery_contact = RecoveryContact {
            identity: recovery_contact_identity,
            latest_messaging_key: recovery_contact_messaging_pair.public_key().clone(),
        };

        // Create backup with one identity
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault,
            journalist_identity,
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact],
            1,
            now(),
        )
        .expect("Failed to create backup");

        // Attempt to restore with different identity - should fail
        let result = coverup_initiate_restore_step(
            different_identity, // Different identity!
            signed_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            &[backup_admin_encryption_pair],
            now(),
        );

        assert!(
            result.is_err(),
            "Restore should fail with different journalist identity"
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("journalist identity does not match"));

        Ok(())
    }

    #[test]
    fn test_round_trip_backup_and_restore_k2() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();

        // Create three recovery contacts (n=3)
        let (rc1_identity, _, rc1_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let (rc2_identity, _, rc2_messaging_pair) =
            create_test_journalist("recovery_contact2".to_string())?;
        let (rc3_identity, _, rc3_messaging_pair) =
            create_test_journalist("recovery_contact3".to_string())?;

        let encrypted_vault = create_test_vault_data();

        // Create recovery contacts
        let recovery_contact1 = RecoveryContact {
            identity: rc1_identity,
            latest_messaging_key: rc1_messaging_pair.public_key().clone(),
        };
        let recovery_contact2 = RecoveryContact {
            identity: rc2_identity,
            latest_messaging_key: rc2_messaging_pair.public_key().clone(),
        };
        let recovery_contact3 = RecoveryContact {
            identity: rc3_identity,
            latest_messaging_key: rc3_messaging_pair.public_key().clone(),
        };

        // Step 1: Create backup with k=2, n=3
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault.clone(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact1, recovery_contact2, recovery_contact3],
            2, // k=2
            now(),
        )
        .expect("Failed to create backup");

        // Step 2: Initiate restore
        let backup_state = coverup_initiate_restore_step(
            journalist_identity.clone(),
            signed_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )
        .expect("Failed to initiate restore");

        // Step 3: Two recovery contacts unwrap their shares (need k=2 shares)
        let share_for_first_contact = backup_state.encrypted_shares[0].1.clone();
        let wrapped_share1 = sentinel_restore_try_unwrap_and_wrap_share_step(
            share_for_first_contact,
            vec![rc1_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share 1")
        .expect("No share 1 could be unwrapped");

        let share_for_second_contact = backup_state.encrypted_shares[1].1.clone();
        let wrapped_share2 = sentinel_restore_try_unwrap_and_wrap_share_step(
            share_for_second_contact,
            vec![rc2_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share 2")
        .expect("No share 2 could be unwrapped");

        // Step 4: Complete restore with 2 shares (k=2)
        let restored_vault = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share1, wrapped_share2],
            &[backup_admin_encryption_pair],
        )
        .expect("Failed to finish restore");

        // Verify the round-trip worked
        assert_eq!(encrypted_vault, restored_vault);

        Ok(())
    }

    #[test]
    fn test_k2_requires_two_shares() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();

        // Create three recovery contacts (n=3)
        let (rc1_identity, _, rc1_messaging_pair) =
            create_test_journalist("recovery_contact1".to_string())?;
        let (rc2_identity, _, rc2_messaging_pair) =
            create_test_journalist("recovery_contact2".to_string())?;
        let (rc3_identity, _, rc3_messaging_pair) =
            create_test_journalist("recovery_contact3".to_string())?;

        let encrypted_vault = create_test_vault_data();

        // Create recovery contacts
        let recovery_contact1 = RecoveryContact {
            identity: rc1_identity,
            latest_messaging_key: rc1_messaging_pair.public_key().clone(),
        };
        let recovery_contact2 = RecoveryContact {
            identity: rc2_identity,
            latest_messaging_key: rc2_messaging_pair.public_key().clone(),
        };
        let recovery_contact3 = RecoveryContact {
            identity: rc3_identity,
            latest_messaging_key: rc3_messaging_pair.public_key().clone(),
        };

        // Step 1: Create backup with k=2, n=3
        let signed_backup_data = sentinel_create_backup(
            encrypted_vault.clone(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![recovery_contact1, recovery_contact2, recovery_contact3],
            2, // k=2
            now(),
        )
        .expect("Failed to create backup");

        // Step 2: Initiate restore
        let backup_state = coverup_initiate_restore_step(
            journalist_identity.clone(),
            signed_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )
        .expect("Failed to initiate restore");

        // Step 3: Only one recovery contact unwraps their share
        let share_for_backup_contact = backup_state.encrypted_shares[0].1.clone();
        let wrapped_share1 = sentinel_restore_try_unwrap_and_wrap_share_step(
            share_for_backup_contact,
            vec![rc1_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        )
        .expect("Failed to unwrap share 1")
        .expect("No share 1 could be unwrapped");

        // Step 4: Try to complete restore with only 1 share - should fail
        let result = coverup_finish_restore_step(
            backup_state,
            vec![wrapped_share1],
            &[backup_admin_encryption_pair],
        );

        assert!(
            result.is_err(),
            "Restore should fail with only 1 share when k=2"
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Not enough unwrapped shares"));

        Ok(())
    }

    #[test]
    fn test_n_exceeds_max_share_count() -> anyhow::Result<()> {
        // Create test data
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let encrypted_vault = create_test_vault_data();

        // Create 256 recovery contacts (n=256 exceeds u8::MAX which is 255)
        let mut recovery_contacts = Vec::new();
        for i in 0..256 {
            let (identity, _, messaging_pair) =
                create_test_journalist(format!("recovery_contact{}", i))?;
            recovery_contacts.push(RecoveryContact {
                identity,
                latest_messaging_key: messaging_pair.public_key().clone(),
            });
        }

        // Attempt to create backup with n=256 - should fail during ShareCount conversion
        let result = sentinel_create_backup(
            encrypted_vault,
            journalist_identity,
            journalist_signing_pair,
            backup_admin_encryption_pair.public_key().clone(),
            recovery_contacts,
            1, // k=1
            now(),
        );

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Number of recovery contacts (n=256) exceeds maximum allowed"));

        Ok(())
    }

    #[test]
    fn test_unwrap_step_refuses_unlabelled_plaintext() -> anyhow::Result<()> {
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (_, _, contact_messaging_pair) = create_test_journalist("contact1".to_string())?;

        // A ciphertext sealed to the contact's messaging key that is not a backup share, e.g.
        // a source message an attacker wants decrypted. It has the share's raw length.
        let arbitrary_payload = SecretSharingShare::from_unencrypted_bytes(
            b"not a labelled share, but 32 byte".to_vec(),
        )?;
        let unlabelled: AnonymousBox<SecretSharingShare> = AnonymousBox::encrypt(
            &contact_messaging_pair
                .public_key()
                .clone()
                .to_public_encryption_key(),
            arbitrary_payload,
        )?;
        let unlabelled = EncryptedSecretShare::from_vec_unchecked(unlabelled.into());

        let result = sentinel_restore_try_unwrap_and_wrap_share_step(
            unlabelled,
            vec![contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        );

        let error = result.expect_err("An unlabelled plaintext must abort");
        assert!(error.to_string().contains("Not a journalist vault backup"));
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::SecretShareLabelInvalid)
        ));
        // The plaintext must not leak through the error
        assert!(!error.to_string().contains("not a labelled share"));

        Ok(())
    }

    #[test]
    fn test_unwrap_step_refuses_returned_share_label() -> anyhow::Result<()> {
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (_, _, contact_messaging_pair) = create_test_journalist("contact1".to_string())?;

        // A share carrying the label of the other direction must not be accepted
        let share = SecretSharingShare::from_unencrypted_bytes(vec![9u8; 32])?;
        let returned_labelled: AnonymousBox<ReturnedShare> = AnonymousBox::encrypt(
            &contact_messaging_pair
                .public_key()
                .clone()
                .to_public_encryption_key(),
            ReturnedShare::new(share),
        )?;
        let wrong_direction = EncryptedSecretShare::from_vec_unchecked(returned_labelled.into());

        let result = sentinel_restore_try_unwrap_and_wrap_share_step(
            wrong_direction,
            vec![contact_messaging_pair],
            backup_admin_encryption_pair.public_key().clone(),
        );

        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn test_finish_step_rejects_unlabelled_returned_share() -> anyhow::Result<()> {
        let (journalist_identity, journalist_signing_pair, _) =
            create_test_journalist("journalist1".to_string())?;
        let backup_admin_encryption_pair = create_test_backup_admin_encryption_key_pair();
        let (contact_identity, _, contact_messaging_pair) =
            create_test_journalist("contact1".to_string())?;

        let verified_backup_data = sentinel_create_backup(
            create_test_vault_data(),
            journalist_identity.clone(),
            journalist_signing_pair.clone(),
            backup_admin_encryption_pair.public_key().clone(),
            vec![RecoveryContact {
                identity: contact_identity,
                latest_messaging_key: contact_messaging_pair.public_key().clone(),
            }],
            1,
            now(),
        )?;
        let backup_state = coverup_initiate_restore_step(
            journalist_identity,
            verified_backup_data.to_unverified()?,
            journalist_signing_pair.public_key(),
            std::slice::from_ref(&backup_admin_encryption_pair),
            now(),
        )?;

        // A box sealed to the admin key whose plaintext carries no label
        let raw_share = SecretSharingShare::from_unencrypted_bytes(vec![9u8; 32])?;
        let unlabelled: AnonymousBox<SecretSharingShare> = AnonymousBox::encrypt(
            &backup_admin_encryption_pair
                .public_key()
                .clone()
                .to_public_encryption_key(),
            raw_share,
        )?;
        let unlabelled = WrappedSecretShare::from_vec_unchecked(unlabelled.into());

        let result = coverup_finish_restore_step(
            backup_state,
            vec![unlabelled],
            &[backup_admin_encryption_pair],
        );
        assert!(result.is_err());

        Ok(())
    }
}
