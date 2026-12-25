import { test, expect } from "./helpers/mockedTest";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { clickSidebarSession } from "./helpers/sidebar";

// Comprehensive parallel matrix verifying wheel scrolling, clicking, selection recovery,
// batching, focus preservation, and keyboard input on both alt-screen and normal-screen panes.
test.describe("Web live terminal wheel & click matrix", () => {
  test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

  async function openSession(page: Parameters<typeof mockTerminalApis>[0]) {
    const handle = await mockTerminalApis(page, { liveHistory: 200 });
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    const scroller = page.locator("[data-live-terminal] > div").first();
    await scroller.waitFor({ state: "visible", timeout: 10_000 });
    return { handle, scroller };
  }

  async function pushAlt(handle: Awaited<ReturnType<typeof mockTerminalApis>>, sgr: boolean, rows = 30) {
    const content =
      Array.from({ length: rows }, (_, i) => `ALT row ${String(i).padStart(3, "0")} sample selectable text`).join(
        "\n",
      ) + "\n";
    await handle.pushLiveFrame({
      content,
      rows,
      history: 0,
      cursor: { x: 2, y: rows - 1 },
      altScreen: true,
      mouse: true,
      mouseSgr: sgr,
    });
  }

  const rawBin = (handle: Awaited<ReturnType<typeof mockTerminalApis>>, from: number) =>
    handle.liveInput
      .slice(from)
      .map((b) => b.toString("latin1"))
      .join("");

  test("alt+SGR: wheel before click, click center/top/bottom, wheel after click", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    const cx = box.x + box.width / 2;

    let from = handle.liveInput.length;
    await page.mouse.move(cx, box.y + box.height / 2);
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");

    for (const frac of [0.15, 0.5, 0.85]) {
      from = handle.liveInput.length;
      await page.mouse.click(cx, box.y + box.height * frac);
      await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<0;");
      from = handle.liveInput.length;
      await page.mouse.wheel(0, -120);
      await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");
      from = handle.liveInput.length;
      await page.mouse.wheel(0, 120);
      await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<65;");
    }
  });

  test("alt+SGR: jitter click and double click keep wheel working", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;

    await page.mouse.move(cx, cy);
    await page.mouse.down();
    await page.mouse.move(cx + 8, cy + 2);
    await page.mouse.up();
    let from = handle.liveInput.length;
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");

    await page.mouse.dblclick(cx, cy);
    from = handle.liveInput.length;
    await page.mouse.wheel(0, 120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<65;");
  });

  test("alt+SGR: right click keeps wheel working", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;

    let from = handle.liveInput.length;
    await page.mouse.click(cx, cy, { button: "right" });
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<2;");
    from = handle.liveInput.length;
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");
  });

  test("alt+SGR: stale DOM selection clears on wheel without deadlocking", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    await page.evaluate(() => {
      const content = document.querySelector("[data-live-content]")!;
      const row = content.querySelector("div")!;
      const range = document.createRange();
      range.selectNodeContents(row);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
      document.dispatchEvent(new Event("selectionchange"));
    });
    expect(await page.evaluate(() => window.getSelection()?.isCollapsed)).toBe(false);

    const box = (await scroller.boundingBox())!;
    const from = handle.liveInput.length;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");
    expect(await page.evaluate(() => window.getSelection()?.isCollapsed)).toBe(true);
  });

  test("alt+SGR: stale DOM selection clears on click and wheel continues working", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    await page.evaluate(() => {
      const content = document.querySelector("[data-live-content]")!;
      const row = content.querySelector("div")!;
      const range = document.createRange();
      range.selectNodeContents(row);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
      document.dispatchEvent(new Event("selectionchange"));
    });
    const box = (await scroller.boundingBox())!;
    let from = handle.liveInput.length;
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<0;");
    from = handle.liveInput.length;
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");
  });

  test("alt+SGR: rapid 50-wheel burst delivers batched binary frames cleanly", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);

    const beforeMsgs = handle.liveInput.length;
    for (let i = 0; i < 50; i++) {
      await page.mouse.wheel(0, -120);
    }
    await expect
      .poll(() => {
        const joined = rawBin(handle, beforeMsgs);
        return (joined.match(/\x1b\[<64;/g) ?? []).length;
      })
      .toBeGreaterThanOrEqual(50);
    const frameCount = handle.liveInput.length - beforeMsgs;
    // Batched multi-notch frames must send <= 1 binary WS frame per wheel event.
    expect(frameCount).toBeLessThanOrEqual(50);
  });

  test("alt+X10: wheel before and after click sends legacy X10 reports", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, false);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;

    let from = handle.liveInput.length;
    await page.mouse.move(cx, cy);
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[M");
    await page.mouse.click(cx, cy);
    from = handle.liveInput.length;
    await page.mouse.wheel(0, 120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[M");
  });

  test("normal screen: clicking scrolled-up pane does NOT yank scrollTop to bottom", async ({ page }) => {
    const { scroller } = await openSession(page);
    await expect.poll(() => scroller.evaluate((el) => el.scrollHeight - el.clientHeight)).toBeGreaterThan(200);
    const box = (await scroller.boundingBox())!;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.wheel(0, -400);
    await page.waitForTimeout(200);
    const beforeClick = await scroller.evaluate((el) => ({
      top: el.scrollTop,
      max: el.scrollHeight - el.clientHeight,
    }));
    expect(beforeClick.top).toBeLessThan(beforeClick.max - 100);

    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(250);
    const afterClick = await scroller.evaluate((el) => el.scrollTop);
    expect(Math.abs(afterClick - beforeClick.top)).toBeLessThan(5);

    await page.mouse.wheel(0, -300);
    await page.waitForTimeout(200);
    const afterWheel = await scroller.evaluate((el) => el.scrollTop);
    expect(afterWheel).toBeLessThan(afterClick - 50);
  });

  test("alt+SGR: typing, Shift+Tab, Alt+V, and Ctrl+C work after click + wheel", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    const box = (await scroller.boundingBox())!;
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.wheel(0, -120);
    await page.waitForTimeout(100);

    let from = handle.liveInput.length;
    await page.keyboard.type("你好👍ok");
    await expect.poll(() => Buffer.concat(handle.liveInput.slice(from)).toString("utf8")).toContain("你好👍ok");

    from = handle.liveInput.length;
    await page.keyboard.press("Shift+Tab");
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[Z");

    from = handle.liveInput.length;
    await page.keyboard.press("Alt+KeyV");
    await expect.poll(() => rawBin(handle, from)).toContain("\x1bv");

    from = handle.liveInput.length;
    await page.keyboard.press("Control+c");
    await expect.poll(() => rawBin(handle, from)).toContain("\x03");
  });

  test("alt+SGR: window resize keeps wheel forwarding active after click", async ({ page }) => {
    const { handle, scroller } = await openSession(page);
    await pushAlt(handle, true);
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    await page.setViewportSize({ width: 1024, height: 720 });
    await page.waitForTimeout(300);
    const box = (await scroller.boundingBox())!;
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    const from = handle.liveInput.length;
    await page.mouse.wheel(0, -120);
    await expect.poll(() => rawBin(handle, from)).toContain("\x1b[<64;");
  });
});
