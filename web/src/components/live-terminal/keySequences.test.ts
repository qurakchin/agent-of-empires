import { describe, expect, it } from "vitest";
import { altPrintableMetaKey, controlCode, controlCodeFromKeyEvent } from "./keySequences";

describe("altPrintableMetaKey", () => {
  it.each([
    // Czech Option+u-ring types ";" and Option+Shift+7 on German types "\", so they are text, not Meta.
    ["macOS Option-layer punctuation", { key: ";", code: "Semicolon", shiftKey: false }, true, null],
    ["macOS Option+Shift ASCII", { key: "\\", code: "Digit7", shiftKey: true }, true, null],
    ["non-mac Alt+punctuation", { key: ";", code: "Semicolon", shiftKey: false }, false, ";"],
    ["non-mac Alt+Shift+digit", { key: "!", code: "Digit1", shiftKey: true }, false, "!"],
    ["non-mac Alt+letter", { key: "v", code: "KeyV", shiftKey: false }, false, "v"],
    ["macOS synthetic Alt+letter keeps Meta", { key: "v", code: "KeyV", shiftKey: false }, true, "v"],
    ["macOS Option+letter composes a symbol", { key: "√", code: "KeyV", shiftKey: false }, true, "v"],
    ["macOS Option+Shift+letter", { key: "◊", code: "KeyV", shiftKey: true }, true, "V"],
    ["macOS dead key", { key: "Dead", code: "KeyE", shiftKey: false }, true, null],
  ])("%s", (_name, event, isMac, expected) => {
    expect(altPrintableMetaKey(event, null, isMac)).toBe(expected);
  });
});

describe("controlCode", () => {
  it.each([
    ["lowercase letter", "c", "\x03"],
    ["uppercase letter", "A", "\x01"],
    ["last letter", "z", "\x1a"],
    ["at sign", "@", "\x00"],
    ["left bracket", "[", "\x1b"],
    ["backslash", "\\", "\x1c"],
    ["right bracket", "]", "\x1d"],
    ["caret", "^", "\x1e"],
    ["underscore", "_", "\x1f"],
    ["digit", "1", null],
    ["right brace", "}", null],
    ["full-width bracket", "】", null],
    ["empty string", "", null],
    ["multi-char key", "Enter", null],
  ])("%s", (_name, key, expected) => {
    expect(controlCode(key)).toBe(expected);
  });
});

describe("controlCodeFromKeyEvent", () => {
  it.each([
    ["English Ctrl+]", { key: "]", code: "BracketRight", shiftKey: false }, "\x1d"],
    ["Chinese IME Ctrl+]", { key: "】", code: "BracketRight", shiftKey: false }, "\x1d"],
    ["IME Process Ctrl+]", { key: "Process", code: "BracketRight", shiftKey: false }, "\x1d"],
    ["Chinese IME Ctrl+[", { key: "【", code: "BracketLeft", shiftKey: false }, "\x1b"],
    ["Chinese IME Ctrl+\\", { key: "、", code: "Backslash", shiftKey: false }, "\x1c"],
    ["shifted Ctrl+Shift+] does not fall back", { key: "}", code: "BracketRight", shiftKey: true }, null],
  ])("%s", (_name, event, expected) => {
    expect(controlCodeFromKeyEvent(event)).toBe(expected);
  });
});
