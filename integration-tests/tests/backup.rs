use common::api::models::journalist_id::JournalistIdentity;
use common::backup::get_backup_data_s3::get_latest_journalist_backup_with_s3_info_from_s3;
use common::clap::Stage;
use common::clap::Stage::Development;
use common::crypto::keys::serde::StorableKeyMaterial;
use common::protocol::backup::{coverup_finish_restore_step, coverup_initiate_restore_step};
use common::protocol::backup::{
    sentinel_put_backup_data_to_s3, sentinel_restore_try_unwrap_and_wrap_share_step,
};
use common::protocol::backup_data::EncryptedSecretShare;
use common::protocol::constants::{SECRET_SHARING_K_VALUE, SECRET_SHARING_N_VALUE};
use common::{
    api::forms::{PostBackupIdKeyForm, PostBackupMsgKeyForm},
    backup::{
        keys::{generate_backup_id_key_pair, generate_backup_msg_key_pair},
        roles::{BackupId, BackupMsg},
    },
    crypto::keys::{encryption::SignedEncryptionKeyPair, signing::SignedSigningKeyPair},
    protocol::{
        backup::{sentinel_create_backup, RecoveryContact},
        roles::JournalistMessaging,
    },
};
use integration_tests::api_wrappers::get_and_verify_public_keys;
use integration_tests::{
    api_wrappers::generate_test_journalist,
    secrets::MAILBOX_PASSWORD,
    stack::{CoverDropStack, StackProfile},
};
use journalist_vault::JournalistVault;
use std::io::Cursor;
use std::time::Duration;
use std::{fs, slice};

#[tokio::test]
async fn backup_scenario() {
    integration_tests::utils::init_logger();

    // generated_test_desk in the identity which we are backing up the vault for
    let default_journalist_id = "generated_test_desk";
    let stack = CoverDropStack::builder(StackProfile::CoverDropOnly)
        .with_default_journalist_id(default_journalist_id)
        .build()
        .await;

    // temporary directory to store the recovery state
    let backup_recovery_dir = stack.temp_dir_path().join("backup_recovery");
    fs::create_dir_all(&backup_recovery_dir).expect("Create backup recovery dir");

    // Create a backup keypair for the sentinel to use to encrypt the backup and connect to the journalist vault
    let org_keypair = stack.keys().org_key_pair.clone();

    // Create and upload two sets of backup keys to ensure we can retrieve the latest one later
    let backup_signing_key = create_test_backup_id_key_pair(&stack);
    let backup_signing_key_2 = create_test_backup_id_key_pair(&stack);

    // This helper creates multiple backup message keys and uploads them to the API
    // This is to help test that we can retrieve the latest key later and also supports multiple messages keys per backup id key
    // It returns the last two keys created so we can use them later
    async fn upload_and_save_backup_keys(
        stack: &CoverDropStack,
        backup_signing_key: &SignedSigningKeyPair<BackupId>,
        org_keypair: &SignedSigningKeyPair<common::protocol::roles::Organization>,
    ) -> (
        SignedEncryptionKeyPair<BackupMsg>,
        SignedEncryptionKeyPair<BackupMsg>,
    ) {
        // Write backup keypair to disk for use by the CLI tool
        backup_signing_key
            .to_untrusted()
            .save_to_disk(stack.keys_path())
            .unwrap();

        // Upload the backup signing key
        let post_backup_signing_pk = PostBackupIdKeyForm::new(
            backup_signing_key.public_key().to_untrusted(),
            org_keypair,
            stack.now(),
        )
        .expect("Create PostBackupDataForm");

        stack
            .api_client_uncached()
            .post_backup_signing_pk(post_backup_signing_pk)
            .await
            .expect("Upload backup signing key");

        let backup_encryption_key_1 =
            create_test_backup_msg_key_pair(stack, backup_signing_key.clone());

        let backup_encryption_key_2 =
            create_test_backup_msg_key_pair(stack, backup_signing_key.clone());

        for key in [&backup_encryption_key_1, &backup_encryption_key_2] {
            // Upload the backup encryption key
            let post_backup_encryption_pk = PostBackupMsgKeyForm::new(
                key.public_key().to_untrusted(),
                backup_signing_key,
                stack.now(),
            )
            .expect("Create PostBackupMsgKeyForm");

            stack
                .api_client_uncached()
                .post_backup_encryption_pk(post_backup_encryption_pk)
                .await
                .expect("Upload backup encryption key");

            // Also save to disk for use by the CLI tool
            key.to_untrusted().save_to_disk(stack.keys_path()).unwrap();

            // Sleep a bit to ensure the keys have different timestamps
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
        (backup_encryption_key_1, backup_encryption_key_2)
    }

    let (_, _) = upload_and_save_backup_keys(&stack, &backup_signing_key, &org_keypair).await;

    let (_, backup_encryption_key_2b) =
        upload_and_save_backup_keys(&stack, &backup_signing_key_2, &org_keypair).await;

    // Create the journalist vault to back up
    let journalist_vault = stack.load_static_journalist_vault().await;

    // Extract the journalist identity and signing keypair
    let journalist_identity = journalist_vault.journalist_id().await.unwrap();

    let journalist_signing_pair = journalist_vault
        .latest_journalist_id_key_pair(stack.now())
        .await
        .unwrap()
        .unwrap();

    // Create the recovery contacts who are other journalists who can help recover the vault.
    // Each of them has their own vault and messaging keys.
    let mut recovery_contacts = Vec::new();
    for index in 1..=SECRET_SHARING_N_VALUE {
        recovery_contacts.push(create_recovery_contact(&stack, index).await);
    }
    let recovery_contact_list = recovery_contacts
        .iter()
        .map(|(contact, _)| contact.clone())
        .collect::<Vec<_>>();

    // Create the signed backup data
    let journalist_vault_bytes = stack.load_static_journalist_vault_bytes().await;
    let anchor_org_pks = stack.keys().anchor_org_pks();

    // Get the backup keys from the api first to simulate a real world scenario
    let fresh_public_keys =
        get_and_verify_public_keys(stack.api_client_uncached(), &anchor_org_pks, stack.now())
            .await
            .keys;

    assert!(
        fresh_public_keys.backup_msg_pk_iter().next().is_some(),
        "No backup messaging keys found from API"
    );
    let backup_encryption_key_from_api = fresh_public_keys.latest_backup_msg_pk().unwrap();

    // Make sure we are getting the most recently uploaded backup key
    assert_eq!(
        backup_encryption_key_from_api,
        *backup_encryption_key_2b.public_key()
    );

    // Create the backup data
    let verified_backup_data = sentinel_create_backup(
        journalist_vault_bytes.clone(),
        journalist_identity.clone(),
        journalist_signing_pair.clone(),
        backup_encryption_key_from_api.clone(),
        recovery_contact_list.clone(),
        SECRET_SHARING_K_VALUE.try_into().unwrap(),
        stack.now(),
    )
    .expect("Failed to create backup");
    assert!(!verified_backup_data.backup_data_bytes.0.is_empty());

    // Get a presigned upload url and submit a backup
    sentinel_put_backup_data_to_s3(
        stack.api_client_uncached(),
        &journalist_signing_pair,
        verified_backup_data.clone(),
        stack.now(),
    )
    .await
    .expect("Failed to post backup data to s3");

    // Retrieve the backup data from S3
    let s3_client = stack.s3_client();

    let (retrieved_signed_backup_data, _) = get_latest_journalist_backup_with_s3_info_from_s3(
        s3_client,
        &Development,
        &journalist_identity,
    )
    .await
    .expect("Failed to get backups from s3");

    assert_eq!(
        verified_backup_data.to_unverified().unwrap(),
        retrieved_signed_backup_data
    );

    // Verify the retrieved backup data
    let verified_retrieved_signed_backup_data =
        retrieved_signed_backup_data.to_verified(journalist_signing_pair.public_key(), stack.now());

    assert!(verified_retrieved_signed_backup_data.is_ok());

    let verified_retrieved_signed_backup_data = verified_retrieved_signed_backup_data.unwrap();

    // Check the contents of the backup data matches what we originally created
    let retrieved_backup_data_bytes = verified_retrieved_signed_backup_data.backup_data().unwrap();

    // Initiate restore
    let backup_state = coverup_initiate_restore_step(
        journalist_identity.clone(),
        retrieved_backup_data_bytes
            .to_backup_data_with_signature(&journalist_signing_pair)
            .unwrap(),
        journalist_signing_pair.public_key(),
        slice::from_ref(&backup_encryption_key_2b),
        stack.now(),
    )
    .expect("Failed to initiate restore");

    // Recovery contacts 1 and 3 unwrap their shares
    let wrapped_share_1 = sentinel_restore_try_unwrap_and_wrap_share_step(
        backup_state.encrypted_shares[0].1.clone(),
        vec![recovery_contacts[0].1.clone()],
        backup_encryption_key_2b.public_key().clone(),
    )
    .expect("Failed to unwrap share 1")
    .expect("No share could be unwrapped");
    let wrapped_share_3 = sentinel_restore_try_unwrap_and_wrap_share_step(
        backup_state.encrypted_shares[2].1.clone(),
        vec![recovery_contacts[2].1.clone()],
        backup_encryption_key_2b.public_key().clone(),
    )
    .expect("Failed to unwrap share 3")
    .expect("No share could be unwrapped");

    // Complete restore. The threshold is read from the signed backup data.
    let restored_vault = coverup_finish_restore_step(
        backup_state,
        vec![wrapped_share_1, wrapped_share_3],
        std::slice::from_ref(&backup_encryption_key_2b),
    )
    .expect("Failed to finish restore");

    // Verify the round-trip worked
    assert_eq!(journalist_vault_bytes.clone(), restored_vault);

    // Replace the vault file with the restored vault to verify it can be opened
    stack
        .save_static_journalist_vault_bytes(restored_vault)
        .await;

    let restored_vault = stack.load_static_journalist_vault().await;

    assert_eq!(
        restored_vault.journalist_id().await.unwrap(),
        journalist_identity
    );

    //
    // Also check the CLI tools can also retrieve the stored backup correctly
    //

    // Step 1: Submit the bundle to the API (online)
    let response_bundle_path = admin::backup_initiate_restore(
        stack.api_client_uncached().base_url.clone(),
        stack.s3_client(),
        &Development,
        &backup_recovery_dir,
        &journalist_identity,
    )
    .await
    .expect("Admin CLI initiate restore submit");

    // Step 2: Finalize the restore process (offline/air-gapped)
    let (backup_output_path, wrapped_shares_paths) = admin::backup_initiate_restore_finalize(
        &response_bundle_path,
        stack.keys_path().to_path_buf(),
        &backup_recovery_dir,
        stack.now(),
        Cursor::new("yes\n"),
    )
    .await
    .expect("Admin CLI initiate restore finalize");

    // Load the wrapped shares from disk and extract recipient identity from filename
    let encrypted_shares = wrapped_shares_paths
        .iter()
        .filter_map(|path| {
            let share_base64 = fs::read_to_string(path).expect("Read wrapped share file from disk");
            let encrypted_share = EncryptedSecretShare::from_base64_string(&share_base64).ok()?;

            // Extract journalist ID from filename (format: restore-{timestamp}-share-{num}-{recipient-id}.recovery-share.txt)
            let filename = path.file_name()?.to_str()?;

            // Split from right to extract recipient-id before .recovery-share.txt extension
            let journalist_id_str = filename
                .strip_suffix(".recovery-share.txt")?
                .rsplit('-')
                .next()?;

            let journalist_id = JournalistIdentity::new(journalist_id_str).ok()?;

            Some((journalist_id, encrypted_share))
        })
        .collect::<Vec<_>>();

    // Recovery contacts 1 and 2 unwrap and re-wrap their shares
    let rewrapped_share_1 = sentinel_restore_try_unwrap_and_wrap_share_step(
        encrypted_shares[0].1.clone(),
        vec![recovery_contacts[0].1.clone()],
        backup_encryption_key_2b.public_key().clone(),
    )
    .expect("Failed to unwrap share 1")
    .expect("No share could be unwrapped");
    let rewrapped_share_2 = sentinel_restore_try_unwrap_and_wrap_share_step(
        encrypted_shares[1].1.clone(),
        vec![recovery_contacts[1].1.clone()],
        backup_encryption_key_2b.public_key().clone(),
    )
    .expect("Failed to unwrap share 2")
    .expect("No share could be unwrapped");
    let rewrapped_shares = vec![rewrapped_share_1, rewrapped_share_2];
    assert_eq!(rewrapped_shares.len(), SECRET_SHARING_K_VALUE);

    // Fewer than K shares must not be enough to restore the vault
    let restore_with_too_few_shares = admin::backup_complete_restore(
        &backup_output_path,
        &backup_recovery_dir,
        stack.keys_path(),
        rewrapped_shares[..SECRET_SHARING_K_VALUE - 1].to_vec(),
        stack.now(),
    )
    .await;
    assert!(restore_with_too_few_shares.is_err());

    let restored_vault_via_cli_path = admin::backup_complete_restore(
        &backup_output_path,
        &backup_recovery_dir,
        stack.keys_path(),
        rewrapped_shares,
        stack.now(),
    )
    .await
    .expect("Admin CLI complete restore");

    let restored_vault_via_cli_bytes =
        fs::read(restored_vault_via_cli_path).expect("Load restored journalist vault via cli");

    // Replace the vault file with the restored vault to verify it can be opened
    stack
        .save_static_journalist_vault_bytes(restored_vault_via_cli_bytes)
        .await;

    let restored_vault = stack.load_static_journalist_vault().await;

    assert_eq!(
        restored_vault.journalist_id().await.unwrap(),
        journalist_identity
    );

    // Create backup data with a wrong identity (this should fail)
    let wrong_identity = JournalistIdentity::new("non_existent_journalist").unwrap();
    let verified_backup_data_wrong_identity = sentinel_create_backup(
        journalist_vault_bytes.clone(),
        wrong_identity,
        journalist_signing_pair.clone(),
        backup_encryption_key_from_api.clone(),
        recovery_contact_list.clone(),
        SECRET_SHARING_K_VALUE.try_into().unwrap(),
        stack.now(),
    )
    .expect("Failed to create backup");
    assert!(!verified_backup_data_wrong_identity
        .backup_data_bytes
        .0
        .is_empty());

    // Get a presigned upload url and submit a backup
    sentinel_put_backup_data_to_s3(
        stack.api_client_uncached(),
        &journalist_signing_pair,
        verified_backup_data_wrong_identity.clone(),
        stack.now(),
    )
    .await
    .expect("Failed to post backup data to s3");

    let response_bundle_path = admin::backup_initiate_restore(
        stack.api_client_uncached().base_url.clone(),
        stack.s3_client(),
        &Development,
        &backup_recovery_dir,
        &journalist_identity,
    )
    .await
    .expect("initiate restore should succeed");

    let backup_initiate_restore_finalize_result = admin::backup_initiate_restore_finalize(
        &response_bundle_path,
        stack.keys_path().to_path_buf(),
        &backup_recovery_dir,
        stack.now(),
        Cursor::new("yes\n"),
    )
    .await;
    assert!(
        backup_initiate_restore_finalize_result.is_err(),
        "Initiate restore should fail with wrong identity in backup data"
    );
}

/// Creates another journalist, with their own vault, to act as a recovery contact. Returns the
/// contact and the messaging key pair that only that journalist holds.
async fn create_recovery_contact(
    stack: &CoverDropStack,
    index: usize,
) -> (
    RecoveryContact,
    SignedEncryptionKeyPair<JournalistMessaging>,
) {
    // The journalist id is derived from the display name, e.g. generated_test_journalist_1
    let display_name = format!("Generated Test Journalist {index}");
    let journalist_id = display_name.to_lowercase().replace(' ', "_");

    generate_test_journalist(
        stack.api_client_cached(),
        stack.keys_path(),
        stack.temp_dir_path(),
        stack.now(),
        Some(display_name),
        None,
    )
    .await;

    let vault_path = stack.temp_dir_path().join(format!("{journalist_id}.vault"));

    let vault = JournalistVault::open(&vault_path, MAILBOX_PASSWORD, Stage::Development)
        .await
        .expect("Load journalist vault");

    let messaging_pair = vault
        .latest_msg_key_pair(stack.now())
        .await
        .unwrap()
        .unwrap();

    let contact = RecoveryContact {
        identity: vault.journalist_id().await.unwrap(),
        latest_messaging_key: messaging_pair.public_key().clone(),
    };

    (contact, messaging_pair)
}

fn create_test_backup_msg_key_pair(
    stack: &CoverDropStack,
    signing_key_pair: SignedSigningKeyPair<BackupId>,
) -> SignedEncryptionKeyPair<BackupMsg> {
    generate_backup_msg_key_pair(&signing_key_pair, stack.now())
}

fn create_test_backup_id_key_pair(stack: &CoverDropStack) -> SignedSigningKeyPair<BackupId> {
    generate_backup_id_key_pair(&stack.keys().org_key_pair, stack.now())
}
