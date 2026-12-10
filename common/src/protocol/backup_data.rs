use crate::api::models::journalist_id::{JournalistIdentity, MAX_JOURNALIST_IDENTITY_LEN};
use crate::crypto::keys::signing::traits::PublicSigningKey;
use crate::crypto::keys::signing::{SignedPublicSigningKey, SignedSigningKeyPair};
use crate::crypto::keys::untrusted::signing::UntrustedSignedPublicSigningKey;
use crate::crypto::{
    AnonymousBox, Encryptable, SecretBox, SecretSharingShare, ShareCount, Signable, Signature,
};
use crate::padded_byte_vector::SteppingPaddedByteVector;
use crate::protocol::roles::JournalistId;
use crate::Error;
use anyhow::Context;
use base64::prelude::BASE64_STANDARD_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Decode;
use std::fmt::Debug;
use std::marker::PhantomData;
use zeroize::Zeroize;

/// We pad the Sentinel backups to the next multiple of 1 MiB.
pub const BACKUP_PADDING_STEPS: usize = 1024 * 1024;

pub type BackupEncryptedPaddedVault = SecretBox<SteppingPaddedByteVector<BACKUP_PADDING_STEPS>>;

/// Versioned label that starts the associated data of the backup vault encryption.
const JOURNALIST_VAULT_BACKUP_AAD_LABEL_PREFIX: &str = "journalist-vault-backup/v1/";

/// The associated data that binds the encrypted backup vault to the journalist it belongs to.
pub fn journalist_vault_backup_aad(journalist_identity: &JournalistIdentity) -> Vec<u8> {
    format!("{JOURNALIST_VAULT_BACKUP_AAD_LABEL_PREFIX}{journalist_identity}").into_bytes()
}

/// Helper for (de)serializing the `BackupEncryptedPaddedVault` as a byte array. We use this
/// instead of implementing (de)serialization directly on the `SecretBox` type, because we want to
/// use a more compact byte array representation instead of the default JSON representation that we
/// have adopted for similar types.
#[derive(Serialize, Deserialize)]
struct VaultBytes(Vec<u8>);

impl BackupEncryptedPaddedVault {
    pub fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let helper = VaultBytes(self.as_bytes().to_vec());
        helper.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let helper = VaultBytes::deserialize(deserializer)?;
        Ok(BackupEncryptedPaddedVault::from_vec_unchecked(helper.0))
    }
}

/// Label inside the plaintext of a secret share that is encrypted for a recovery contact.
pub const CONTACT_SHARE_LABEL: &[u8] = b"journalist-vault-backup-secret-share";

/// Label inside the plaintext of a secret share that a recovery contact returns to the backup
/// admin.
pub const RETURNED_SHARE_LABEL: &[u8] = b"journalist-vault-backup-secret-share-returned";

/// Marker type that fixes the label of a [`LabelledShare`].
pub trait ShareLabel {
    const LABEL: &'static [u8];
}

pub struct ContactShareLabel;
impl ShareLabel for ContactShareLabel {
    const LABEL: &'static [u8] = CONTACT_SHARE_LABEL;
}

pub struct ReturnedShareLabel;
impl ShareLabel for ReturnedShareLabel {
    const LABEL: &'static [u8] = RETURNED_SHARE_LABEL;
}

/// The plaintext of a sealed share: `label_len (1 byte) || label || share`.
///
/// Sealed boxes do not authenticate any associated data, so the label has to live inside the
/// plaintext. Decrypting fails with [`Error::SecretShareLabelMismatch`] if the label is missing or
/// wrong.
pub struct LabelledShare<L: ShareLabel> {
    encoded: Vec<u8>,
    marker: PhantomData<L>,
}

impl<L: ShareLabel> LabelledShare<L> {
    pub fn new(mut share: SecretSharingShare) -> Self {
        let share_bytes = share.as_unencrypted_bytes();
        let mut encoded = Vec::with_capacity(1 + L::LABEL.len() + share_bytes.len());
        encoded.push(L::LABEL.len() as u8);
        encoded.extend_from_slice(L::LABEL);
        encoded.extend_from_slice(share_bytes);
        share.zeroize();
        Self {
            encoded,
            marker: PhantomData,
        }
    }

    /// Returns a copy of the share without its label.
    pub fn share(&self) -> Result<SecretSharingShare, Error> {
        let share_bytes = self
            .encoded
            .get(1 + L::LABEL.len()..)
            .ok_or(Error::SecretShareLabelInvalid)?
            .to_vec();
        SecretSharingShare::from_unencrypted_bytes(share_bytes)
    }
}

impl<L: ShareLabel> Encryptable for LabelledShare<L> {
    fn as_unencrypted_bytes(&self) -> &[u8] {
        &self.encoded
    }

    fn from_unencrypted_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let label_matches = bytes.split_first().is_some_and(|(len, rest)| {
            usize::from(*len) == L::LABEL.len() && rest.starts_with(L::LABEL)
        });
        if !label_matches {
            return Err(Error::SecretShareLabelInvalid);
        }
        Ok(Self {
            encoded: bytes,
            marker: PhantomData,
        })
    }
}

impl<L: ShareLabel> Clone for LabelledShare<L> {
    fn clone(&self) -> Self {
        Self {
            encoded: self.encoded.clone(),
            marker: PhantomData,
        }
    }
}

impl<L: ShareLabel> PartialEq for LabelledShare<L> {
    fn eq(&self, other: &Self) -> bool {
        self.encoded == other.encoded
    }
}

impl<L: ShareLabel> Eq for LabelledShare<L> {}

impl<L: ShareLabel> Drop for LabelledShare<L> {
    fn drop(&mut self) {
        self.encoded.zeroize();
    }
}

impl<L: ShareLabel> Debug for LabelledShare<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LabelledShare")
            .field("len", &self.encoded.len())
            .finish()
    }
}

/// A secret share, labelled for a recovery contact.
pub type ContactShare = LabelledShare<ContactShareLabel>;

/// A secret share, labelled for the way back from a recovery contact to the backup admin.
pub type ReturnedShare = LabelledShare<ReturnedShareLabel>;

/// A secret share encrypted under another journalists messaging key.
pub type EncryptedSecretShare = AnonymousBox<ContactShare>;

impl Encryptable for EncryptedSecretShare {
    fn as_unencrypted_bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    fn from_unencrypted_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        Ok(AnonymousBox::<ContactShare>::from_vec_unchecked(bytes))
    }
}

impl EncryptedSecretShare {
    pub fn from_base64_string(s: &str) -> anyhow::Result<Self> {
        let bytes = BASE64_STANDARD_NO_PAD.decode(s).with_context(|| {
            format!(
                "Failed to decode EncryptedSecretShare from base64 string: {}",
                s
            )
        })?;
        Ok(AnonymousBox::<ContactShare>::from_vec_unchecked(bytes))
    }

    pub fn to_base64_string(&self) -> String {
        BASE64_STANDARD_NO_PAD.encode(self.as_bytes())
    }
}

/// A secret share that a recovery contact encrypted under the backup admin's encryption key.
pub type WrappedSecretShare = AnonymousBox<ReturnedShare>;

impl WrappedSecretShare {
    pub fn from_base64_string(s: &str) -> anyhow::Result<Self> {
        let bytes = BASE64_STANDARD_NO_PAD.decode(s).with_context(|| {
            format!(
                "Failed to decode WrappedSecretShare from base64 string: {}",
                s
            )
        })?;
        Ok(AnonymousBox::<ReturnedShare>::from_vec_unchecked(bytes))
    }

    pub fn to_base64_string(&self) -> String {
        BASE64_STANDARD_NO_PAD.encode(self.as_bytes())
    }
}

/// A share encrypted for a recovery contact, together with the identity of that recovery contact.
/// See [`SerializedEncryptedShareForRecipient`] for the encoding that is wrapped under the backup
/// admin encryption key.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct EncryptedShareForRecipient {
    recipient: JournalistIdentity,
    encrypted_share: EncryptedSecretShare,
}

impl EncryptedShareForRecipient {
    pub fn new(recipient: JournalistIdentity, encrypted_share: EncryptedSecretShare) -> Self {
        Self {
            recipient,
            encrypted_share,
        }
    }

    pub fn recipient(&self) -> &JournalistIdentity {
        &self.recipient
    }

    pub fn encrypted_share(&self) -> &EncryptedSecretShare {
        &self.encrypted_share
    }

    pub fn serialize(&self) -> SerializedEncryptedShareForRecipient {
        let id_bytes = self.recipient.as_ref().as_bytes();
        let share_bytes = self.encrypted_share.as_bytes();
        let mut bytes = Vec::with_capacity(HEADER_LEN + share_bytes.len());
        // `JournalistIdentity::new` guarantees the length is at most MAX_JOURNALIST_IDENTITY_LEN
        bytes.push(id_bytes.len() as u8);
        bytes.extend_from_slice(id_bytes);
        bytes.resize(HEADER_LEN, 0);
        bytes.extend_from_slice(share_bytes);
        SerializedEncryptedShareForRecipient { bytes }
    }
}

/// Length of the fixed size header of a [`SerializedEncryptedShareForRecipient`]: the identity
/// length followed by the identity padded to [`MAX_JOURNALIST_IDENTITY_LEN`] bytes.
const HEADER_LEN: usize = 1 + MAX_JOURNALIST_IDENTITY_LEN;

/// The plaintext of a share wrapped under the backup admin encryption key: the identity of the
/// recovery contact and the share encrypted for them.
///
/// The encoding is:
/// ```text
///     id_len (1 byte) ||
///     identity ||
///     zero padding up to MAX_JOURNALIST_IDENTITY_LEN bytes ||
///     encrypted share
/// ```
/// The identity field has a fixed size so that the ciphertext length does not reveal anything about the recovery contact.
/// Sealed boxes do not authenticate any associated data, so the identity has to live inside the plaintext.
#[derive(Clone, Eq, PartialEq)]
pub struct SerializedEncryptedShareForRecipient {
    bytes: Vec<u8>,
}

impl SerializedEncryptedShareForRecipient {
    pub fn to_encrypted_share_for_recipient(&self) -> Result<EncryptedShareForRecipient, Error> {
        let bytes = &self.bytes;
        if bytes.len() <= HEADER_LEN {
            return Err(Error::EncryptedShareForRecipientInvalid);
        }

        let id_len = usize::from(bytes[0]);
        if id_len == 0 || id_len > MAX_JOURNALIST_IDENTITY_LEN {
            return Err(Error::EncryptedShareForRecipientInvalid);
        }

        let (id_bytes, padding) = bytes[1..HEADER_LEN].split_at(id_len);
        if padding.iter().any(|b| *b != 0) {
            return Err(Error::EncryptedShareForRecipientInvalid);
        }

        let id =
            std::str::from_utf8(id_bytes).map_err(|_| Error::EncryptedShareForRecipientInvalid)?;
        let recipient =
            JournalistIdentity::new(id).map_err(|_| Error::EncryptedShareForRecipientInvalid)?;
        let encrypted_share = AnonymousBox::from_vec_unchecked(bytes[HEADER_LEN..].to_vec());

        Ok(EncryptedShareForRecipient::new(recipient, encrypted_share))
    }
}

impl Encryptable for SerializedEncryptedShareForRecipient {
    fn as_unencrypted_bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn from_unencrypted_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let serialized = Self { bytes };
        // Reject malformed input when decrypting, rather than when the content is first used
        serialized.to_encrypted_share_for_recipient()?;
        Ok(serialized)
    }
}

impl Debug for SerializedEncryptedShareForRecipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerializedEncryptedShareForRecipient")
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// An encrypted secret share additionally encrypted under the backup admin encryption key,
/// together with the identity of the recovery contact it is encrypted for.
pub type BackupEncryptedSecretShare = AnonymousBox<SerializedEncryptedShareForRecipient>;

impl BackupEncryptedSecretShare {
    pub fn from_base64_string(s: &str) -> anyhow::Result<Self> {
        let bytes = BASE64_STANDARD_NO_PAD.decode(s).with_context(|| {
            format!(
                "Failed to decode BackupEncryptedSecretShare from base64 string: {}",
                s
            )
        })?;
        Ok(AnonymousBox::<SerializedEncryptedShareForRecipient>::from_vec_unchecked(bytes))
    }

    pub fn to_base64_string(&self) -> String {
        BASE64_STANDARD_NO_PAD.encode(self.as_bytes())
    }
}

/// The data structure that is backed up by a journalist and can be used to recover their vault.
#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, Debug)]
pub struct BackupData {
    pub journalist_identity: JournalistIdentity,
    #[serde(with = "BackupEncryptedPaddedVault")]
    pub backup_encrypted_padded_vault: BackupEncryptedPaddedVault,
    /// One entry per recovery contact. The identity of the recovery contact is only available
    /// after decrypting the entry with the backup admin key, so the number of recovery contacts
    /// is all that can be learned from this list without that key.
    pub wrapped_encrypted_shares: Vec<BackupEncryptedSecretShare>,
    /// The number of shares required to restore this backup. Backups created before this field
    /// was introduced always used a threshold of one.
    /// TODO this default can be removed in 14 days, when all backups created without a k value are
    /// removed from S3.
    /// https://github.com/guardian/coverdrop-internal/issues/4376
    #[serde(default = "legacy_threshold_k")]
    pub threshold_k: ShareCount,
    pub created_at: DateTime<Utc>,
}

/// The threshold `k` that was used by all backups that do not record it explicitly.
pub fn legacy_threshold_k() -> ShareCount {
    1
}

impl BackupData {
    pub(crate) fn to_bytes(&self) -> anyhow::Result<BackupDataBytes> {
        serde_cbor::to_vec(self)
            .context("Failed to serialize BackupData to bytes")
            .map(BackupDataBytes)
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        serde_cbor::from_slice(bytes).context("Failed to deserialize BackupData from bytes")
    }

    pub fn to_backup_data_with_signature(
        &self,
        journalist_identity_key_pair: &SignedSigningKeyPair<JournalistId>,
    ) -> anyhow::Result<BackupDataWithSignature> {
        let bytes = self.to_bytes()?;
        let signature = journalist_identity_key_pair.sign(&bytes);
        Ok(BackupDataWithSignature {
            backup_data_bytes: bytes,
            backup_data_signature: signature,
            signed_with: journalist_identity_key_pair
                .public_key()
                .clone()
                .to_untrusted(),
        })
    }
}

/// Helper for (de)serializing the `BackupData` as a byte array that can be signed/verified.
#[derive(Serialize, Deserialize, Clone, Decode, PartialEq, Eq, Debug)]
pub struct BackupDataBytes(pub Vec<u8>);

impl BackupDataBytes {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl Signable for BackupDataBytes {
    fn as_signable_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// A `BackupData` along with a signature by the journalist's identity key. This allows
/// verification that the backup was indeed created by the journalist who owns the identity.
/// The fields are non-public to ensure that callsites need to verify.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct BackupDataWithSignature {
    backup_data_bytes: BackupDataBytes,
    backup_data_signature: Signature<BackupDataBytes>,
    signed_with: UntrustedSignedPublicSigningKey<JournalistId>,
}

impl BackupDataWithSignature {
    pub fn new(
        backup_data_bytes: BackupDataBytes,
        backup_data_signature: Signature<BackupDataBytes>,
        journalist_identity_key_pair: UntrustedSignedPublicSigningKey<JournalistId>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            backup_data_bytes,
            backup_data_signature,
            signed_with: journalist_identity_key_pair,
        })
    }

    pub fn from_vec_unchecked(data: Vec<u8>) -> anyhow::Result<Self> {
        let signed_backup_data: BackupDataWithSignature = serde_json::from_slice(&data)
            .map_err(|e| anyhow::anyhow!("Failed to deserialize SignedBackupData: {}", e))?;
        Ok(signed_backup_data)
    }

    pub fn signed_with(&self) -> &UntrustedSignedPublicSigningKey<JournalistId> {
        &self.signed_with
    }

    pub fn to_verified(
        self,
        journalist_identity_public_key: &SignedPublicSigningKey<JournalistId>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<VerifiedBackupData> {
        // Verify that the keys match
        if self.signed_with.key != journalist_identity_public_key.key {
            return Err(anyhow::anyhow!(
                "The signed_with key does not match the provided journalist identity public key"
            ));
        }

        // Verify the signature
        journalist_identity_public_key.verify(
            &self.backup_data_bytes,
            &self.backup_data_signature,
            now,
        )?;

        Ok(VerifiedBackupData {
            backup_data_bytes: self.backup_data_bytes,
            backup_data_signature: self.backup_data_signature,
            signed_with: journalist_identity_public_key.clone(),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VerifiedBackupData {
    pub backup_data_bytes: BackupDataBytes,
    pub backup_data_signature: Signature<BackupDataBytes>,
    pub signed_with: SignedPublicSigningKey<JournalistId>,
}

impl VerifiedBackupData {
    pub fn to_unverified(self) -> anyhow::Result<BackupDataWithSignature> {
        let res = BackupDataWithSignature {
            backup_data_bytes: self.backup_data_bytes,
            backup_data_signature: self.backup_data_signature,
            signed_with: self.signed_with.to_untrusted(),
        };
        Ok(res)
    }

    pub fn backup_data(&self) -> anyhow::Result<BackupData> {
        BackupData::from_bytes(self.backup_data_bytes.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{SecretBoxKey, SECRET_BOX_KEY_LEN};
    use crate::protocol::roles::JournalistProvisioning;
    use crate::time::now;
    use rand::RngCore;

    #[test]
    fn backup_data_round_trip() -> anyhow::Result<()> {
        let backup_data = _create_sample_backup_data()?;

        let bytes = backup_data.to_bytes()?;
        let deserialized_backup_data = BackupData::from_bytes(&bytes.0)?;

        assert_eq!(backup_data, deserialized_backup_data);

        // Reserializing should yield the same bytes
        let reserialized_bytes = deserialized_backup_data.to_bytes()?;
        assert_eq!(bytes.0, reserialized_bytes.0);
        Ok(())
    }

    #[test]
    fn backup_data_without_threshold_defaults_to_legacy_threshold() -> anyhow::Result<()> {
        // The layout of `BackupData` from before `threshold_k` was introduced
        #[derive(Serialize)]
        struct LegacyBackupData {
            journalist_identity: JournalistIdentity,
            #[serde(with = "BackupEncryptedPaddedVault")]
            backup_encrypted_padded_vault: BackupEncryptedPaddedVault,
            wrapped_encrypted_shares: Vec<BackupEncryptedSecretShare>,
            created_at: DateTime<Utc>,
        }

        let current = _create_sample_backup_data()?;
        let legacy = LegacyBackupData {
            journalist_identity: current.journalist_identity.clone(),
            backup_encrypted_padded_vault: current.backup_encrypted_padded_vault.clone(),
            wrapped_encrypted_shares: current.wrapped_encrypted_shares.clone(),
            created_at: current.created_at,
        };

        let legacy_bytes = serde_cbor::to_vec(&legacy)?;
        let deserialized = BackupData::from_bytes(&legacy_bytes)?;

        assert_eq!(deserialized.threshold_k, 1);
        assert_eq!(
            deserialized.wrapped_encrypted_shares,
            current.wrapped_encrypted_shares
        );
        Ok(())
    }

    #[test]
    fn encrypted_secret_share_base64_round_trip() -> anyhow::Result<()> {
        let original_share = BackupEncryptedSecretShare::from_vec_unchecked(vec![1, 2, 3, 4, 5]);
        let base64_string = original_share.to_base64_string();
        let decoded_share = BackupEncryptedSecretShare::from_base64_string(&base64_string)?;
        assert_eq!(original_share, decoded_share);

        let original_share = EncryptedSecretShare::from_vec_unchecked(vec![1, 2, 3, 4, 5]);
        let base64_string = original_share.to_base64_string();
        let decoded_share = EncryptedSecretShare::from_base64_string(&base64_string)?;
        assert_eq!(original_share, decoded_share);

        Ok(())
    }

    #[test]
    fn labelled_share_round_trip() -> Result<(), Error> {
        let share = SecretSharingShare::from_unencrypted_bytes(vec![7u8; 32])?;
        let labelled = ContactShare::new(share.clone());

        let decoded =
            ContactShare::from_unencrypted_bytes(labelled.as_unencrypted_bytes().to_vec())?;
        assert!(decoded.share().unwrap() == share);
        Ok(())
    }

    #[test]
    fn labelled_share_rejects_missing_or_wrong_label() {
        let share = SecretSharingShare::from_unencrypted_bytes(vec![7u8; 32]).unwrap();

        // Unlabelled share bytes, as in backups created before labels were introduced
        let result = ContactShare::from_unencrypted_bytes(vec![7u8; 32]);
        assert!(matches!(result, Err(Error::SecretShareLabelInvalid)));

        // Arbitrary and empty payloads
        assert!(ContactShare::from_unencrypted_bytes(b"hello".to_vec()).is_err());
        assert!(ContactShare::from_unencrypted_bytes(vec![]).is_err());

        // The contact and returned labels are not interchangeable in either direction, even
        // though one label is a prefix of the other
        let returned = ReturnedShare::new(share.clone());
        let result = ContactShare::from_unencrypted_bytes(returned.as_unencrypted_bytes().to_vec());
        assert!(matches!(result, Err(Error::SecretShareLabelInvalid)));
        let contact = ContactShare::new(share);
        let result = ReturnedShare::from_unencrypted_bytes(contact.as_unencrypted_bytes().to_vec());
        assert!(matches!(result, Err(Error::SecretShareLabelInvalid)));

        // Truncated label
        let result = ContactShare::from_unencrypted_bytes(
            contact.as_unencrypted_bytes()[..CONTACT_SHARE_LABEL.len()].to_vec(),
        );
        assert!(matches!(result, Err(Error::SecretShareLabelInvalid)));
    }

    #[test]
    fn encrypted_share_for_recipient_round_trip() -> Result<(), Error> {
        let encrypted_share = EncryptedSecretShare::from_vec_unchecked(vec![1, 2, 3, 4, 5]);

        let max_len_id = "a".repeat(MAX_JOURNALIST_IDENTITY_LEN);
        for id in ["a", "journalist_456", max_len_id.as_str()] {
            let identity = JournalistIdentity::new(id)?;
            let original =
                EncryptedShareForRecipient::new(identity.clone(), encrypted_share.clone());

            let decoded = SerializedEncryptedShareForRecipient::from_unencrypted_bytes(
                original.serialize().as_unencrypted_bytes().to_vec(),
            )?
            .to_encrypted_share_for_recipient()?;
            assert_eq!(decoded.recipient(), &identity);
            assert_eq!(decoded.encrypted_share(), &encrypted_share);
        }
        Ok(())
    }

    #[test]
    fn encrypted_share_for_recipient_has_fixed_length_prefix_for_any_identity() -> Result<(), Error>
    {
        let encrypted_share = EncryptedSecretShare::from_vec_unchecked(vec![9; 40]);
        let short =
            EncryptedShareForRecipient::new(JournalistIdentity::new("a")?, encrypted_share.clone());
        let long = EncryptedShareForRecipient::new(
            JournalistIdentity::new(&"b".repeat(MAX_JOURNALIST_IDENTITY_LEN))?,
            encrypted_share,
        );
        assert_eq!(
            short.serialize().as_unencrypted_bytes().len(),
            long.serialize().as_unencrypted_bytes().len()
        );
        Ok(())
    }

    #[test]
    fn encrypted_share_for_recipient_rejects_malformed_input() -> Result<(), Error> {
        type Serialized = SerializedEncryptedShareForRecipient;

        let header_len = 1 + MAX_JOURNALIST_IDENTITY_LEN;
        let identity = JournalistIdentity::new("journalist_456")?;
        let valid = EncryptedShareForRecipient::new(
            identity,
            EncryptedSecretShare::from_vec_unchecked(vec![1, 2, 3]),
        );
        let valid_bytes = valid.serialize().as_unencrypted_bytes().to_vec();

        // Empty, header only (no share) and arbitrary payloads
        assert!(Serialized::from_unencrypted_bytes(vec![]).is_err());
        assert!(Serialized::from_unencrypted_bytes(valid_bytes[..header_len].to_vec()).is_err());
        assert!(Serialized::from_unencrypted_bytes(b"hello".to_vec()).is_err());

        // Zero length and too long identity lengths
        let mut bytes = valid_bytes.clone();
        bytes[0] = 0;
        assert!(Serialized::from_unencrypted_bytes(bytes).is_err());
        let mut bytes = valid_bytes.clone();
        bytes[0] = (MAX_JOURNALIST_IDENTITY_LEN + 1) as u8;
        assert!(Serialized::from_unencrypted_bytes(bytes).is_err());

        // Non-zero padding
        let mut bytes = valid_bytes.clone();
        bytes[header_len - 1] = 1;
        assert!(Serialized::from_unencrypted_bytes(bytes).is_err());

        // Identity that is not a valid journalist identity (contains a '/')
        let mut bytes = valid_bytes;
        bytes[1] = b'/';
        assert!(Serialized::from_unencrypted_bytes(bytes).is_err());

        Ok(())
    }

    #[test]
    fn signed_backup_data_round_trip() -> anyhow::Result<()> {
        let now = now();
        let backup_data = _create_sample_backup_data()?;

        // Self-signed key pair for testing
        let journalist_provisioning_key: SignedSigningKeyPair<JournalistProvisioning> =
            SignedSigningKeyPair::generate()
                .to_self_signed_key_pair(now + chrono::Duration::days(30));
        let journalist_identity_key_pair: SignedSigningKeyPair<JournalistId> =
            SignedSigningKeyPair::generate().to_signed_key_pair_with_identity(
                &journalist_provisioning_key,
                now + chrono::Duration::days(30),
                &JournalistIdentity::new("journalist_123").unwrap(),
            );
        let journalist_identity_public_key = journalist_identity_key_pair.public_key().clone();

        let signed_backup_data =
            backup_data.to_backup_data_with_signature(&journalist_identity_key_pair)?;
        let signed_backup_data_bytes = serde_json::to_vec(&signed_backup_data)?;

        // Happy path
        let signed_backup_data: BackupDataWithSignature =
            serde_json::from_slice(&signed_backup_data_bytes)?;
        let verified_backup_data =
            signed_backup_data.to_verified(&journalist_identity_public_key, now)?;
        let deserialized_backup_data = verified_backup_data.backup_data()?;
        assert_eq!(backup_data, deserialized_backup_data);

        // Failure path: tampered data
        let mut tampered_bytes = signed_backup_data_bytes.clone();
        // Flip a bit to simulate tampering. For the next person editing: be careful to not break
        // the JSON structure...
        tampered_bytes[32] ^= 0x01;
        let tampered_signed_backup_data: BackupDataWithSignature =
            serde_json::from_slice(&tampered_bytes)?;
        let result = tampered_signed_backup_data.to_verified(&journalist_identity_public_key, now);
        assert!(result.is_err(), "Tampered data should fail verification");

        // Failure path: expired key
        let expired_time = now + chrono::Duration::days(31);
        let signed_backup_data =
            backup_data.to_backup_data_with_signature(&journalist_identity_key_pair)?;
        let result = signed_backup_data.to_verified(&journalist_identity_public_key, expired_time);
        assert!(result.is_err(), "Expired key should fail verification");

        Ok(())
    }

    fn _create_sample_backup_data() -> Result<BackupData, Error> {
        let journalist_identity = JournalistIdentity::new("journalist_123")?;
        let mut rng = rand::thread_rng();
        let mut vault_data = vec![0u8; 500 * 1024]; // 500 KiB of data
        rng.fill_bytes(&mut vault_data);
        let padded_vault = SteppingPaddedByteVector::new(vault_data)?;
        let backup_encrypted_padded_vault = SecretBox::encrypt(
            &SecretBoxKey::from([0u8; SECRET_BOX_KEY_LEN]),
            &journalist_vault_backup_aad(&journalist_identity),
            padded_vault,
        )?;
        let backup_encrypted_share_1: BackupEncryptedSecretShare =
            AnonymousBox::from_vec_unchecked(vec![1, 2, 3]);
        let backup_encrypted_share_2: BackupEncryptedSecretShare =
            AnonymousBox::from_vec_unchecked(vec![4, 5, 6]);
        let backup_data = BackupData {
            journalist_identity,
            backup_encrypted_padded_vault,
            wrapped_encrypted_shares: vec![backup_encrypted_share_1, backup_encrypted_share_2],
            threshold_k: 2,
            created_at: now(),
        };
        Ok(backup_data)
    }
}
