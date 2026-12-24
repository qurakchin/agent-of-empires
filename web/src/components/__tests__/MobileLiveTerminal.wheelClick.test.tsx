// @vitest-environment jsdom
// Regression tests for Web live terminal click/wheel/focus/selection fixes:
// 1. Desktop focus never yanks normal-screen scrollback back to the bottom.
// 2. Hidden textarea focus always passes `{ preventScroll: true }`.
// 3. Stale DOM selection in alt-screen mouse mode never deadlocks wheel or click.
// 4. Multi-notch wheel bursts coalesce into a single `forwardWheel(..., count)` call.

import { describe, expect, it, vi } from "vitest";
import { act, fireEvent } from "@testing-library/react";
import { alt, installResizeObserver, linesFrame, renderLiveTerminal } from "./liveTerminalHarness";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));
installResizeObserver();

describe("MobileLiveTerminal wheel/click/focus regressions", () => {
  it("batches multi-notch wheel events into one forwardWheel call with count", () => {
    const view = renderLiveTerminal({
      frame: linesFrame(["a", "b", "c"], { ...alt, rows: 3 }),
    });
    const wheel = view.props.forwardWheel as ReturnType<typeof vi.fn>;
    fireEvent.wheel(view.scroller, { deltaY: -85 });
    expect(wheel).toHaveBeenCalledTimes(1);
    expect(wheel.mock.calls[0]![0]).toBe(true);
    expect(wheel.mock.calls[0]![1]).toBe(true);
    expect(wheel.mock.calls[0]![4]).toBe(5);
  });

  it("clears a stale DOM selection on wheel in forward mode instead of deadlocking", () => {
    const view = renderLiveTerminal({
      frame: linesFrame(["hello world", "second line", "third line"], { ...alt, rows: 3 }),
    });
    const wheel = view.props.forwardWheel as ReturnType<typeof vi.fn>;
    const row = view.content().querySelector("div")!;
    const range = document.createRange();
    range.selectNodeContents(row);
    const sel = document.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(range);
    act(() => {
      document.dispatchEvent(new Event("selectionchange"));
    });
    expect(sel.isCollapsed).toBe(false);

    fireEvent.wheel(view.scroller, { deltaY: -60 });
    expect(sel.isCollapsed).toBe(true);
    expect(wheel).toHaveBeenCalledTimes(1);
    expect(wheel.mock.calls[0]![0]).toBe(true);
  });

  it("clears a stale DOM selection on plain pointerDown and still focuses with preventScroll", () => {
    const view = renderLiveTerminal({
      frame: linesFrame(["selectable row", "line 2", "line 3"], { ...alt, rows: 3 }),
    });
    const button = view.props.forwardButton as ReturnType<typeof vi.fn>;
    const focusSpy = vi.spyOn(view.input(), "focus");
    const row = view.content().querySelector("div")!;
    const range = document.createRange();
    range.selectNodeContents(row);
    const sel = document.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(range);
    act(() => {
      document.dispatchEvent(new Event("selectionchange"));
    });

    fireEvent.pointerDown(view.scroller, { pointerType: "mouse", button: 0, clientX: 20, clientY: 20 });
    expect(sel.isCollapsed).toBe(true);
    expect(button).toHaveBeenCalledTimes(1);
    expect(focusSpy).toHaveBeenCalledWith({ preventScroll: true });
  });

  it("uses preventScroll when clicking a normal-screen pane on desktop and does not yank reading mode", () => {
    const lines = Array.from({ length: 80 }, (_, i) => `row-${i}`);
    const view = renderLiveTerminal({
      frame: linesFrame(lines, { rows: 10, altScreen: false, mouse: false }),
      reading: true,
    });
    const focusSpy = vi.spyOn(view.input(), "focus");
    const returnToLive = view.props.returnToLive as ReturnType<typeof vi.fn>;
    fireEvent.click(view.scroller);
    expect(focusSpy).toHaveBeenCalledWith({ preventScroll: true });
    fireEvent.focus(view.input());
    expect(returnToLive).not.toHaveBeenCalled();
  });

  it("still forwards wheel immediately after click and jitter drag", () => {
    const view = renderLiveTerminal({
      frame: linesFrame(["top", "mid", "bot"], { ...alt, rows: 3 }),
    });
    const wheel = view.props.forwardWheel as ReturnType<typeof vi.fn>;
    const button = view.props.forwardButton as ReturnType<typeof vi.fn>;
    fireEvent.pointerDown(view.scroller, { pointerType: "mouse", button: 0, clientX: 20, clientY: 20 });
    fireEvent.pointerMove(view.scroller, { pointerType: "mouse", button: 0, clientX: 24, clientY: 20 });
    fireEvent.pointerUp(view.scroller, { pointerType: "mouse", button: 0, clientX: 24, clientY: 20 });
    fireEvent.click(view.scroller);
    fireEvent.wheel(view.scroller, { deltaY: 60 });
    expect(button.mock.calls.length).toBeGreaterThanOrEqual(2);
    expect(wheel).toHaveBeenCalledTimes(1);
    expect(wheel.mock.calls[0]![0]).toBe(false);
  });
});
