// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, screen } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { makeSession, makeWorkspace, renderRow } from "./fixtures";

const ws = (over: Partial<SessionResponse>) => makeWorkspace("w", [makeSession(over)]);

afterEach(cleanup);

describe("sidebar stop-cause marker", () => {
  it("shows a muted chip for plain Stopped rows with a recorded cause", () => {
    renderRow(ws({ status: "Stopped", stop_cause: "user" }));
    const chip = screen.getByLabelText("Stopped manually");
    expect(chip.textContent).toBe("▪stopped");
    expect(chip.getAttribute("title")).toBe("Stopped manually — click to confirm before starting");
    cleanup();

    renderRow(ws({ status: "Stopped", stop_cause: "idle_timeout" }));
    const timeout = screen.getByLabelText("Stopped after idle timeout");
    expect(timeout.textContent).toBe("▪timeout");
  });

  it("keeps leading badge icons upright while inheriting the muted chip color", () => {
    renderRow(ws({ status: "Stopped", stop_cause: "user" }));
    const stopChip = screen.getByLabelText("Stopped manually");
    const stopIcon = stopChip.querySelector('[aria-hidden="true"]')!;
    expect(stopIcon.textContent).toBe("▪");
    expect(stopIcon.className).toContain("not-italic");
    expect(stopIcon.className).not.toContain("text-text-primary");
    expect(stopChip.className).toContain("text-text-dim");
    cleanup();

    renderRow(ws({ status: "Stopped", snoozed_until: "2099-01-01T00:00:00Z" }));
    const snoozeChip = screen.getByLabelText("Snoozed");
    const snoozeIcon = snoozeChip.querySelector('[aria-hidden="true"]')!;
    expect(snoozeIcon.textContent).toBe("◔");
    expect(snoozeIcon.className).toContain("not-italic");
    expect(snoozeIcon.className).not.toContain("text-text-primary");
    expect(snoozeChip.className).toContain("text-text-dim");
    cleanup();

    renderRow(ws({ status: "Stopped", archived_at: "2026-01-01T00:00:00Z" }));
    const archivedIcon = screen.getByLabelText("Archived").querySelector("svg")!;
    expect(archivedIcon.getAttribute("class")).toContain("not-italic");
    expect(archivedIcon.getAttribute("class")).not.toContain("text-text-primary");
  });

  it("stays absent for old rows, other statuses, structured rows and snoozed rows", () => {
    for (const over of [
      { status: "Stopped" as const },
      { status: "Idle" as const, stop_cause: "user" as const },
      { status: "Stopped" as const, stop_cause: "user" as const, view: "structured" as const },
      { status: "Stopped" as const, stop_cause: "user" as const, snoozed_until: "2099-01-01T00:00:00Z" },
    ]) {
      renderRow(ws(over));
      expect(screen.queryByLabelText("Stopped manually")).toBeNull();
      expect(screen.queryByLabelText("Stopped after idle timeout")).toBeNull();
      cleanup();
    }
  });
});
