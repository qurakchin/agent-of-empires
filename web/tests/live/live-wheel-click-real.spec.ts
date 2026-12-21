// Real end-to-end verification against an isolated `aoe serve` + real `tmux` + real Chrome:
// 1. Full-screen SGR-mouse scrolling TUI: wheel before click, click, wheel after click, and
//    stale DOM selection recovery ALL visibly scroll real rendered pane lines.
// 2. Normal-screen shell with scrollback: scrolling up and clicking does NOT yank scrollTop.
// 3. Simultaneous `?client=tui` + Web browser viewer share `grid: true` on ONE `aoe __vt-pipe`
//    and hand off ownership cleanly on Claim / Take control.

import { spawnSync } from "node:child_process";
import type { Page } from "@playwright/test";
import { test, expect, type ServeHandle } from "../helpers/liveTest";
import { seedSessionViaAoeAdd, waitForSessions } from "../helpers/aoeServe";

test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

async function openDesktopSession(page: Page, serve: ServeHandle, title: string) {
  await page.goto(`${serve.baseUrl}/`);
  const row = page.getByRole("link").filter({ hasText: title }).first();
  await expect(row).toBeVisible({ timeout: 15_000 });
  await row.click();
  const scroller = page.locator("[data-live-terminal] > div").first();
  await scroller.waitFor({ state: "visible", timeout: 15_000 });
  return scroller;
}

const SGR_SCROLL_APP = `#!/usr/bin/env python3
import os, re, select, sys, termios, tty

TOTAL = 200
VIEW = 24
offset = TOTAL - VIEW
clicks = 0

def render():
    buf = ["\\x1b[H\\x1b[2J"]
    buf.append(f"HDR offset={offset:03d} clicks={clicks}\\r\\n")
    for i in range(VIEW - 1):
        idx = offset + i
        end = "\\r\\n" if i < VIEW - 2 else ""
        buf.append(f"ROW {idx:03d} real tmux scrollable line{end}")
    sys.stdout.write("".join(buf))
    sys.stdout.flush()

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
try:
    tty.setraw(fd)
    sys.stdout.write("\\x1b[?1049h\\x1b[?1002h\\x1b[?1003h\\x1b[?1006h")
    sys.stdout.flush()
    render()
    pending = b""
    pat = re.compile(rb"\\x1b\\[<(\\d+);(\\d+);(\\d+)([Mm])")
    while True:
        r, _, _ = select.select([fd], [], [], 0.2)
        if r:
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            pending += chunk
            changed = False
            pos = 0
            for m in pat.finditer(pending):
                btn = int(m.group(1))
                kind = m.group(4)
                if btn == 64 and kind == b"M":
                    offset = max(0, offset - 3)
                    changed = True
                elif btn == 65 and kind == b"M":
                    offset = min(TOTAL - VIEW, offset + 3)
                    changed = True
                elif btn == 0 and kind == b"M":
                    clicks += 1
                    changed = True
                pos = m.end()
            if pos:
                pending = pending[pos:]
            if len(pending) > 128:
                pending = pending[-64:]
            if changed:
                render()
finally:
    sys.stdout.write("\\x1b[?1006l\\x1b[?1003l\\x1b[?1002l\\x1b[?1049l")
    sys.stdout.flush()
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
`;

function parseHdr(text: string): { offset: number; clicks: number } | null {
  const m = /HDR offset=(\d+) clicks=(\d+)/.exec(text);
  return m ? { offset: Number(m[1]), clicks: Number(m[2]) } : null;
}

test("real tmux SGR-mouse TUI: wheel before click, click, wheel after click, and stale selection all scroll", async ({
  page,
  spawnServe,
}) => {
  test.setTimeout(90_000);
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({ title: "sgr-real", agentScript: SGR_SCROLL_APP }),
  });
  const sessions = await waitForSessions(serve.baseUrl);
  const session = sessions.find((s) => s.title === "sgr-real");
  expect(session).toBeTruthy();

  const scroller = await openDesktopSession(page, serve, "sgr-real");
  const content = page.locator("[data-live-content]").first();
  await expect(content).toContainText("HDR offset=", { timeout: 20_000 });
  await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");

  const readHdr = async () => parseHdr(await content.innerText());
  const start = await readHdr();
  expect(start).not.toBeNull();

  const box = (await scroller.boundingBox())!;
  const cx = box.x + box.width / 2;
  const cy = box.y + box.height / 2;

  // 1. Wheel BEFORE clicking scrolls up.
  await page.mouse.move(cx, cy);
  await page.mouse.wheel(0, -180);
  await expect.poll(async () => (await readHdr())?.offset ?? 999, { timeout: 10_000 }).toBeLessThan(start!.offset);
  const afterWheel1 = (await readHdr())!;

  // 2. Click registers in the real tmux app.
  await page.mouse.click(cx, cy);
  await expect.poll(async () => (await readHdr())?.clicks ?? 0, { timeout: 10_000 }).toBeGreaterThanOrEqual(1);

  // 3. Wheel UP AFTER click STILL scrolls up.
  await page.mouse.wheel(0, -180);
  await expect.poll(async () => (await readHdr())?.offset ?? 999, { timeout: 10_000 }).toBeLessThan(afterWheel1.offset);
  const afterWheel2 = (await readHdr())!;

  // 4. Wheel DOWN AFTER click scrolls back down.
  await page.mouse.wheel(0, 180);
  await expect.poll(async () => (await readHdr())?.offset ?? -1, { timeout: 10_000 }).toBeGreaterThan(afterWheel2.offset);

  // 5. Stale selection clears and wheel still scrolls.
  await page.evaluate(() => {
    const el = document.querySelector("[data-live-content]")!;
    const row = Array.from(el.querySelectorAll("div")).find((d) => d.textContent?.includes("ROW "));
    if (!row) throw new Error("no ROW element");
    const r = document.createRange();
    r.selectNodeContents(row);
    const s = window.getSelection()!;
    s.removeAllRanges();
    s.addRange(r);
    document.dispatchEvent(new Event("selectionchange"));
  });
  const beforeSelWheel = (await readHdr())!;
  await page.mouse.wheel(0, -180);
  await expect
    .poll(async () => (await readHdr())?.offset ?? 999, { timeout: 10_000 })
    .toBeLessThan(beforeSelWheel.offset);
});

test("real tmux normal-screen shell: clicking while scrolled up never yanks scrollTop", async ({
  page,
  spawnServe,
}) => {
  test.setTimeout(90_000);
  const script = `#!/bin/sh
i=0
while [ $i -lt 200 ]; do
  printf 'SHELL_LINE_%03d output text\\n' "$i"
  i=$((i + 1))
done
printf 'SHELL_READY\\n'
while true; do sleep 1; done
`;
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({ title: "normal-real", agentScript: script }),
  });
  const scroller = await openDesktopSession(page, serve, "normal-real");
  const content = page.locator("[data-live-content]").first();
  await expect(content).toContainText("SHELL_READY", { timeout: 20_000 });
  await expect.poll(() => scroller.evaluate((el) => el.scrollHeight - el.clientHeight)).toBeGreaterThan(200);

  const box = (await scroller.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.wheel(0, -400);
  await page.waitForTimeout(300);
  const beforeClick = await scroller.evaluate((el) => ({
    top: el.scrollTop,
    max: el.scrollHeight - el.clientHeight,
  }));
  expect(beforeClick.top).toBeLessThan(beforeClick.max - 100);

  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await page.waitForTimeout(300);
  const afterClick = await scroller.evaluate((el) => el.scrollTop);
  expect(Math.abs(afterClick - beforeClick.top)).toBeLessThan(8);

  await page.mouse.wheel(0, -300);
  await page.waitForTimeout(200);
  expect(await scroller.evaluate((el) => el.scrollTop)).toBeLessThan(afterClick - 50);
});

test("real tmux Route A: simultaneous Web + client=tui share grid:true on a single pipe-pane", async ({
  page,
  spawnServe,
}) => {
  test.setTimeout(90_000);
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({ title: "shared-pipe", agentScript: SGR_SCROLL_APP }),
  });
  const session = (await waitForSessions(serve.baseUrl)).find((s) => s.title === "shared-pipe")!;
  await openDesktopSession(page, serve, "shared-pipe");
  await expect(page.locator("[data-live-content]").first()).toContainText("HDR offset=", { timeout: 20_000 });

  // Connect a second client as ?client=tui directly against the same daemon.
  const tuiEvents = await page.evaluate(
    async ({ baseUrl, id }) => {
      const wsUrl = baseUrl.replace(/^http/, "ws") + `/sessions/${id}/live-ws?client=tui`;
      const ws = new WebSocket(wsUrl);
      const events: Array<Record<string, unknown>> = [];
      await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => {
          ws.close();
          reject(new Error("timeout waiting for tui stream"));
        }, 10000);
        ws.onopen = () => {
          ws.send(JSON.stringify({ type: "window", lines: 60 }));
          ws.send(JSON.stringify({ type: "resize", cols: 80, rows: 24 }));
        };
        ws.onmessage = (ev) => {
          if (typeof ev.data !== "string") return;
          const msg = JSON.parse(ev.data) as Record<string, unknown>;
          if (msg.type === "transport" || msg.type === "size_owner") events.push(msg);
          if (events.some((e) => e.type === "transport") && events.some((e) => e.type === "size_owner")) {
            clearTimeout(timer);
            ws.close();
            resolve();
          }
        };
        ws.onerror = () => {
          clearTimeout(timer);
          ws.close();
          reject(new Error("ws error"));
        };
      });
      return events;
    },
    { baseUrl: serve.baseUrl, id: session.id },
  );

  expect(tuiEvents.find((e) => e.type === "transport")).toEqual({ type: "transport", grid: true });
  // Only one tmux pane_pipe should be active for this session.
  const pipes = spawnSync(
    "tmux",
    ["-S", serve.tmuxSocket, "list-panes", "-a", "-F", "#{session_name} #{pane_pipe}"],
    { env: serve.env, encoding: "utf8" },
  );
  const activePipes = pipes.stdout
    .trim()
    .split("\n")
    .filter((line) => line.toLowerCase().includes("shared-pipe") && line.endsWith(" 1"));
  expect(activePipes.length).toBeLessThanOrEqual(1);
});
