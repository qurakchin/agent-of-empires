// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LiveTerminalView } from "../LiveTerminalView";
import { ConfirmStartStoppedContext } from "../../lib/confirmStartStopped";
import { installResizeObserver } from "./liveTerminalHarness";
import { makeSession } from "./fixtures";
import type { SessionResponse } from "../../lib/types";

const { ensureSession } = vi.hoisted(() => ({
  ensureSession: vi.fn(async () => ({ ok: true, message: null })),
}));

vi.mock("../../lib/token", () => ({ getToken: () => null }));
vi.mock("../../lib/deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => "test-secret" }));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => false }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession,
  ensureTerminal: vi.fn(async () => ({ ok: true })),
  restartSession: vi.fn(),
  pasteImage: vi.fn(),
  isStartRefusal: () => false,
  reportTelemetrySeen: vi.fn(),
}));
const resize = installResizeObserver();

class FakeWS {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = 0;
  binaryType = "blob";
  onopen = null;
  onmessage = null;
  onclose = null;
  constructor() {}
  send() {}
  close() {}
}

beforeEach(() => {
  ensureSession.mockClear();
  vi.stubGlobal("WebSocket", FakeWS);
});
afterEach(() => {
  cleanup();
  resize.clear();
  vi.unstubAllGlobals();
});

const stopped = (over: Partial<SessionResponse> = {}) =>
  makeSession({ id: "stop-1", title: "Stopped one", status: "Stopped", stop_cause: "user", ...over });

describe("LiveTerminalView confirms before implicitly starting a stopped Session", () => {
  it("asks first and starts only after Start", async () => {
    render(<LiveTerminalView session={stopped()} />);
    expect(screen.getByText(/stopped manually/)).not.toBeNull();
    await act(async () => {});
    expect(ensureSession).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
    expect(ensureSession).toHaveBeenCalledWith("stop-1", expect.any(AbortSignal));
  });

  it("Cancel leaves the Session stopped and offers an explicit Start button", async () => {
    render(<LiveTerminalView session={stopped({ stop_cause: "idle_timeout" })} />);
    expect(screen.getByText(/stopped after the idle timeout/)).not.toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await act(async () => {});
    expect(ensureSession).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Start Session" }));
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
  });

  it("respects the setting and passes through old or structured rows", async () => {
    const { unmount } = render(
      <ConfirmStartStoppedContext.Provider value={false}>
        <LiveTerminalView session={stopped()} />
      </ConfirmStartStoppedContext.Provider>,
    );
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
    unmount();
    cleanup();
    ensureSession.mockClear();

    render(<LiveTerminalView session={stopped({ stop_cause: undefined })} />);
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
    cleanup();
    ensureSession.mockClear();

    render(<LiveTerminalView session={stopped({ view: "structured" })} />);
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
  });

  it("does not prompt for a read-only view", async () => {
    render(<LiveTerminalView readOnly session={stopped()} />);
    await act(async () => {});
    expect(ensureSession).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
  });
});
