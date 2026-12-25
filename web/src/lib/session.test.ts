import { it, expect, beforeEach, afterEach, vi } from "vitest";
import { isSessionActive, stopCauseOf, STOP_CAUSE_TEXT } from "./session";
import type { SessionResponse, SessionStatus } from "./types";

const NOW = Date.parse("2026-05-01T12:00:00Z");
const WINDOW = 20 * 60 * 1000;

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date(NOW));
});

afterEach(() => {
  vi.useRealTimers();
});

/** A session that entered its status `ago` ms before NOW. */
const session = (status: SessionStatus, ago: number): Pick<SessionResponse, "status" | "idle_entered_at"> => ({
  status,
  idle_entered_at: new Date(NOW - ago).toISOString(),
});

it("isSessionActive counts fresh idle only with a window, and accepts a bare status", () => {
  expect(isSessionActive(session("Idle", 1_000))).toBe(false);
  expect(isSessionActive(session("Idle", 1_000), WINDOW)).toBe(true);
  expect(isSessionActive(session("Idle", WINDOW + 1_000), WINDOW)).toBe(false);
  expect(isSessionActive("Running")).toBe(true);
  expect(isSessionActive("Idle")).toBe(false);
});

it("stopCauseOf reads only plain Stopped rows with a known cause", () => {
  expect(stopCauseOf({ status: "Stopped", stop_cause: "user" })).toBe("user");
  expect(stopCauseOf({ status: "Stopped", stop_cause: "idle_timeout", view: "terminal" })).toBe("idle_timeout");
  // Older rows, other statuses, structured rows and unknown spellings stay ungated.
  expect(stopCauseOf({ status: "Stopped" })).toBeNull();
  expect(stopCauseOf({ status: "Stopped", stop_cause: null })).toBeNull();
  expect(stopCauseOf({ status: "Idle", stop_cause: "user" })).toBeNull();
  expect(stopCauseOf({ status: "Stopped", stop_cause: "user", view: "structured" })).toBeNull();
  expect(stopCauseOf({ status: "Stopped", stop_cause: "bogus" as never })).toBeNull();
  expect(STOP_CAUSE_TEXT.idle_timeout.phrase).toContain("idle timeout");
});
