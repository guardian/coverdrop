import { EuiButton, EuiFlexGroup, EuiFlexItem } from "@elastic/eui";
import { SECRET_SHARING_N_VALUE } from "../constants";

type BackupContactsMissingKeysToastBodyProps = {
  numActiveContacts: number;
  openBackupContactModal: () => void;
  remove: () => void;
};

export const BackupContactsMissingKeysToastBody = ({
  numActiveContacts,
  openBackupContactModal,
  remove,
}: BackupContactsMissingKeysToastBodyProps) => {
  return (
    <div>
      <p>
        Your vault was backed up, but only {numActiveContacts} of your{" "}
        {SECRET_SHARING_N_VALUE} backup contacts are active. This makes your
        backup harder to recover. Please review your backup contacts.
      </p>
      <EuiFlexGroup justifyContent="flexEnd" gutterSize="s">
        <EuiFlexItem grow={false}>
          <EuiButton
            size="s"
            onClick={() => {
              openBackupContactModal();
              remove();
            }}
          >
            Change backup contacts
          </EuiButton>
        </EuiFlexItem>
      </EuiFlexGroup>
    </div>
  );
};
