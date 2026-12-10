import { EuiButton, EuiFlexGroup, EuiFlexItem } from "@elastic/eui";
import { SECRET_SHARING_N_VALUE } from "../constants";

type SetBackupContactReminderToastBodyProps = {
  numCurrentContacts: number;
  openBackupContactModal: () => void;
  remove: () => void;
};

export const SetBackupContactReminderToastBody = ({
  numCurrentContacts,
  openBackupContactModal,
  remove,
}: SetBackupContactReminderToastBodyProps) => {
  return (
    <div>
      <p>
        Please choose {SECRET_SHARING_N_VALUE - numCurrentContacts} more trusted
        contacts to help you recover your vault if needed.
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
            Choose backup contacts
          </EuiButton>
        </EuiFlexItem>
      </EuiFlexGroup>
    </div>
  );
};
