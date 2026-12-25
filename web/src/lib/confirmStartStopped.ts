import { sessionFlagGate } from "./sessionFlagGate";

/** Asking before an implicit start of a Stopped Session whose last stop recorded
 *  a cause is on by default, matching the server's
 *  `session.confirm_start_stopped_sessions` default. */
const gate = sessionFlagGate("confirm_start_stopped_sessions", true);

export const ConfirmStartStoppedContext = gate.Context;
export const parseConfirmStartStopped = gate.parse;
export const useConfirmStartStoppedSessions = gate.use;
