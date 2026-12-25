import { useRef } from "react";
import type { StopCause } from "../lib/types";
import { STOP_CAUSE_TEXT } from "../lib/session";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { useBusyAction, useConfirmKeys, useDialogFocus } from "./dialogHooks";

interface Props {
  sessionTitle: string;
  stopCause: StopCause;
  onConfirm: () => Promise<void> | void;
  onCancel: () => void;
}

export function StartStoppedSessionDialog({ sessionTitle, stopCause, onConfirm, onCancel }: Props) {
  const [starting, handleConfirm] = useBusyAction(async () => {
    await onConfirm();
  });
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(confirmButtonRef);
  useConfirmKeys(onCancel, handleConfirm, starting);

  return (
    <Dialog
      id="start-stopped-session-dialog"
      title="Start Session"
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton onClick={onCancel} disabled={starting} />
          <ConfirmButton buttonRef={confirmButtonRef} onClick={handleConfirm} busy={starting}>
            {starting ? "Starting..." : "Start"}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        <span className="font-mono text-text-primary">{sessionTitle}</span> was {STOP_CAUSE_TEXT[stopCause].phrase}.
        Starting it runs the agent again; the session and its conversation are kept.
      </p>
    </Dialog>
  );
}
