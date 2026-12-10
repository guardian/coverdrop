import {
  EuiCallOut,
  EuiButton,
  EuiIcon,
  EuiModal,
  EuiModalHeaderTitle,
  EuiModalBody,
  EuiModalHeader,
  EuiComboBox,
  EuiComboBoxOptionOption,
  EuiFlexGroup,
  EuiFlexItem,
  EuiFormRow,
  EuiModalFooter,
} from "@elastic/eui";
import { usePublicInfoStore } from "../state/publicInfo";
import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  getBackupContactCandidateStatuses,
  getBackupContacts,
  setBackupContacts,
} from "../commands/backups";
import { JournalistIdentity } from "../model/bindings/JournalistIdentity";
import { BackupContactCandidateStatus } from "../model/bindings/BackupContactCandidateStatus";
import { RecoveryContactStatus } from "../model/bindings/RecoveryContactStatus";
import { EventType } from "../model/bindings/EventType";
import { Toast } from "@elastic/eui/src/components/toast/global_toast_list";
import { SetBackupContactReminderToastBody } from "./SetBackupContactReminderToastBody";
import { BackupContactsMissingKeysToastBody } from "./BackupContactsMissingKeysToastBody";
import {
  RECOVERY_CONTACT_KEY_MIN_VALIDITY_DAYS,
  SECRET_SHARING_K_VALUE,
  SECRET_SHARING_N_VALUE,
} from "../constants";
import { sizes } from "../styles/sizes";

type ChooseBackupContactModalProps = {
  isOpen: boolean;
  journalistId: string;
  addCustomToast: (toast: Toast) => void;
  removeCustomToast: (id: string) => void;
  openModal: () => void;
  closeModal: () => void;
};

export const ChooseBackupContactModal = ({
  isOpen,
  journalistId,
  addCustomToast,
  removeCustomToast,
  openModal,
  closeModal,
}: ChooseBackupContactModalProps) => {
  const [selectedBackupContacts, setSelectedBackupContacts] = useState<
    JournalistIdentity[]
  >([]);
  const [
    shouldRequireSettingBackupContact,
    setShouldRequireSettingBackupContact,
  ] = useState<boolean>(false);
  // Null until loaded, so contacts aren't flagged before we know their key status.
  const [candidateStatuses, setCandidateStatuses] = useState<
    BackupContactCandidateStatus[] | null
  >(null);

  const refreshIsSettingBackupContactRequired = () =>
    getBackupContacts().then((backupContacts: JournalistIdentity[]) => {
      setShouldRequireSettingBackupContact((prev) => {
        const needToSetContact =
          backupContacts && backupContacts.length < SECRET_SHARING_N_VALUE;
        if (needToSetContact && !prev) {
          const toastId = `backup-contact-${Date.now()}`;
          addCustomToast({
            id: toastId,
            title: "Please set additional backup contacts",
            color: "warning",
            iconType: "help",
            text: (
              <SetBackupContactReminderToastBody
                numCurrentContacts={backupContacts.length}
                openBackupContactModal={openModal}
                remove={() => removeCustomToast(toastId)}
              />
            ),
            onClose: () => removeCustomToast(toastId),
          });
        }
        return needToSetContact;
      });
    });

  useEffect(() => {
    refreshIsSettingBackupContactRequired();
    const timer = setInterval(
      refreshIsSettingBackupContactRequired,
      1000 * 60 /*every minute*/,
    );
    return () => clearInterval(timer);
  }, []);

  // The id of the toast warning that some backup contacts are inactive, if it is showing.
  const missingKeysToastId = useRef<string | null>(null);

  const removeMissingKeysToast = () => {
    if (missingKeysToastId.current) {
      removeCustomToast(missingKeysToastId.current);
      missingKeysToastId.current = null;
    }
  };

  // The backend emits the number of active contacts when an automated backup was created
  // with fewer active contacts than shares.
  useEffect(() => {
    const listener = listen<number>(
      "backup_contacts_missing_keys" satisfies EventType,
      (event) => {
        if (!missingKeysToastId.current) {
          const toastId = `backup-contacts-missing-keys-${Date.now()}`;
          missingKeysToastId.current = toastId;
          addCustomToast({
            id: toastId,
            title: "Some backup contacts are inactive",
            color: "warning",
            iconType: "warning",
            text: (
              <BackupContactsMissingKeysToastBody
                numActiveContacts={event.payload}
                openBackupContactModal={openModal}
                remove={removeMissingKeysToast}
              />
            ),
            onClose: removeMissingKeysToast,
          });
        }
      },
    );
    return () => {
      listener.then((unlisten) => unlisten());
    };
  }, []);

  // Load the saved contacts whenever the modal is opened, rather than on the periodic refresh,
  // so that an in-progress selection isn't overwritten.
  useEffect(() => {
    if (isOpen) {
      getBackupContacts().then((backupContacts: JournalistIdentity[]) =>
        setSelectedBackupContacts(backupContacts ?? []),
      );
      getBackupContactCandidateStatuses().then(setCandidateStatuses);
    }
  }, [isOpen]);

  const submitHandler = async () => {
    await setBackupContacts(selectedBackupContacts);
    // The next automated backup will warn again if the new selection still has inactive contacts.
    removeMissingKeysToast();

    setShouldRequireSettingBackupContact(
      selectedBackupContacts.length < SECRET_SHARING_N_VALUE,
    );
    closeModal();
  };

  const publicInfoStore = usePublicInfoStore();
  const publicInfo = publicInfoStore.getPublicInfo();
  if (!publicInfo) {
    console.log("Public info not available");
    return null;
  }

  // The backup candidates are all the other journalist profiles except this one.
  // TODO change this to the list of sentinel / vault identities
  const backupContactCandidates = publicInfo.journalist_profiles.filter(
    (p) => p.id !== journalistId,
  );

  // Inactive contacts are flagged. Nothing is flagged until the statuses have loaded.
  const statusOf = (id: string | undefined): RecoveryContactStatus => {
    if (!candidateStatuses) {
      return "ACTIVE";
    }
    // A contact we have no status for has no key at all.
    return (
      candidateStatuses.find((s) => s.journalistId === id)?.status ?? "INACTIVE"
    );
  };

  // The icon and a short reason are shown after the name, in both the dropdown and the selected pills.
  const withWarning = (
    option: EuiComboBoxOptionOption<string>,
  ): EuiComboBoxOptionOption<string> => {
    if (statusOf(option.value) === "ACTIVE") {
      return option;
    }
    return {
      ...option,
      append: (
        <EuiFlexGroup
          component="span"
          responsive={false}
          gutterSize="xs"
          alignItems="center"
        >
          <EuiFlexItem grow={false} component="span">
            <EuiIcon type="warning" color="warning" aria-hidden="true" />
          </EuiFlexItem>
          <EuiFlexItem grow={false} component="span">
            Inactive
          </EuiFlexItem>
        </EuiFlexGroup>
      ),
    };
  };

  const plainCandidateOptions: EuiComboBoxOptionOption<string>[] =
    backupContactCandidates
      .filter((candidate) => candidate.status === "VISIBLE")
      .sort((a, b) => (a.sort_name < b.sort_name ? -1 : 1))
      .map((candidate) => ({
        value: candidate.id,
        label: `${candidate.display_name}`,
      }));

  // Inactive contacts can't be selected from the dropdown.
  const backupCandidateOptions = plainCandidateOptions.map((option) => ({
    ...withWarning(option),
    disabled: statusOf(option.value) === "INACTIVE",
  }));

  // A saved contact might not be among the visible candidates any more; fall back to its id.
  const selectedOptions: EuiComboBoxOptionOption<string>[] =
    selectedBackupContacts.map((id) =>
      withWarning(
        plainCandidateOptions.find((option) => option.value === id) ?? {
          value: id,
          label: id,
        },
      ),
    );

  const maxContactsSelected =
    selectedBackupContacts.length >= SECRET_SHARING_N_VALUE;

  // The backup contacts can only be saved once the statuses have loaded and all of them are active.
  const canSubmit =
    candidateStatuses !== null &&
    selectedBackupContacts.length === SECRET_SHARING_N_VALUE &&
    selectedBackupContacts.every((id) => statusOf(id) === "ACTIVE");

  return (
    isOpen && (
      <EuiModal onClose={closeModal} style={sizes.chooseBackupContactModal}>
        <EuiModalHeader>
          <EuiModalHeaderTitle>Choose your backup contacts</EuiModalHeaderTitle>
        </EuiModalHeader>
        <EuiModalBody>
          {shouldRequireSettingBackupContact && (
            <EuiFormRow fullWidth>
              <EuiCallOut
                title="Choose your backup contacts"
                color="warning"
                iconType="help"
              >
                <p>
                  Please choose {SECRET_SHARING_N_VALUE} trusted contacts to
                  help you recover your secure message vault in the event of
                  loss or failure.
                </p>
                <p>
                  Any {SECRET_SHARING_K_VALUE} of them will be able to help
                  convert a vault backup file into a live vault for you to use.
                  You should choose people who use Sentinel frequently, and whom
                  you trust to assist if you should need to access those
                  backups.
                </p>
                <p>
                  Your backup contacts are not able to independently view the
                  content in your vault.
                </p>
              </EuiCallOut>
            </EuiFormRow>
          )}

          {backupContactCandidates.length === 0 ? (
            // this shouldn't ever happen
            <EuiCallOut
              title="No other journalist profiles available"
              color="warning"
              iconType="help"
            >
              <p>
                There are no other journalist profiles available to choose as a
                backup contact. Please contact your administrator for
                assistance.
              </p>
            </EuiCallOut>
          ) : (
            <EuiFormRow
              label={`Select ${SECRET_SHARING_N_VALUE} backup contacts`}
              helpText={`${selectedBackupContacts.length} of ${SECRET_SHARING_N_VALUE} selected. Contacts are inactive if their key expires within ${RECOVERY_CONTACT_KEY_MIN_VALIDITY_DAYS} days.`}
              fullWidth
            >
              <EuiComboBox
                aria-label="Select backup contacts"
                placeholder="Select backup contacts"
                fullWidth
                options={backupCandidateOptions}
                noSuggestions={maxContactsSelected}
                selectedOptions={selectedOptions}
                onChange={(options) =>
                  setSelectedBackupContacts(
                    options
                      .map((option) => option.value)
                      .filter((id): id is string => id !== undefined)
                      .slice(0, SECRET_SHARING_N_VALUE),
                  )
                }
              />
            </EuiFormRow>
          )}
        </EuiModalBody>
        <EuiModalFooter>
          <EuiButton onClick={submitHandler} disabled={!canSubmit}>
            Submit
          </EuiButton>
        </EuiModalFooter>
      </EuiModal>
    )
  );
};
