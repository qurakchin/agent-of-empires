// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { StartStoppedSessionDialog } from "../StartStoppedSessionDialog";

function setup(
  stopCause: "user" | "idle_timeout",
  onConfirm: () => Promise<void> = vi.fn().mockResolvedValue(undefined),
) {
  const onCancel = vi.fn();
  const utils = render(
    <StartStoppedSessionDialog
      sessionTitle="my-session"
      stopCause={stopCause}
      onConfirm={onConfirm}
      onCancel={onCancel}
    />,
  );
  return { ...utils, onConfirm, onCancel, start: screen.getByRole("button", { name: "Start" }) };
}

afterEach(cleanup);

describe("StartStoppedSessionDialog", () => {
  it("focuses Start, confirms on Enter only once while in flight, and cancels on Escape", () => {
    let resolve = () => {};
    const onConfirm = vi.fn(() => new Promise<void>((r) => (resolve = r)));
    const { start, onCancel } = setup("user", onConfirm);
    expect(screen.getByText(/stopped manually/)).not.toBeNull();
    expect(document.activeElement).toBe(start);
    fireEvent.keyDown(document, { key: "Enter" });
    fireEvent.keyDown(document, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
    resolve();
  });

  it("explains an idle-timeout stop", () => {
    setup("idle_timeout");
    expect(screen.getByText(/stopped after the idle timeout/)).not.toBeNull();
    expect(screen.getByText("my-session")).not.toBeNull();
  });
});
