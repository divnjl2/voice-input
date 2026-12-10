import { test, expect } from "@playwright/test";

declare global {
  interface Window {
    overlayTest: {
      count(event: string): number;
      clipboard(): string;
      emit(event: string, payload: unknown): void;
      bounds(): { x: number; y: number; width: number; height: number } | null;
    };
  }
}

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => {
    const callbacks = new Map<number, (event: unknown) => void>();
    const listeners = new Map<number, { event: string; handler: number }>();
    let nextId = 0;
    let clipboard = "previous clipboard";
    let bounds: { x: number; y: number; width: number; height: number } | null =
      null;
    Object.defineProperty(navigator, "clipboard", {
      value: {
        writeText: async (text: string) => {
          clipboard = text;
        },
      },
    });
    Object.assign(window, {
      __TAURI_INTERNALS__: {
        transformCallback: (callback: (event: unknown) => void) => {
          callbacks.set(++nextId, callback);
          return nextId;
        },
        unregisterCallback: (id: number) => callbacks.delete(id),
        invoke: async (cmd: string, args: Record<string, unknown>) => {
          if (cmd === "plugin:event|listen") {
            const id = ++nextId;
            listeners.set(id, args as { event: string; handler: number });
            return id;
          }
          if (cmd === "plugin:event|unlisten")
            listeners.delete(args.eventId as number);
          if (cmd === "get_app_settings") return { app_language: "en" };
          if (cmd === "set_overlay_bounds") bounds = args as typeof bounds;
          if (cmd === "plugin:clipboard-manager|write_text")
            clipboard = args.text as string;
        },
      },
      __TAURI_EVENT_PLUGIN_INTERNALS__: { unregisterListener: () => {} },
      overlayTest: {
        count: (event: string) =>
          [...listeners.values()].filter((item) => item.event === event).length,
        clipboard: () => clipboard,
        bounds: () => bounds,
        emit: (event: string, payload: unknown) => {
          for (const [id, listener] of listeners) {
            if (listener.event === event)
              callbacks.get(listener.handler)?.({ event, id, payload });
          }
        },
      },
    });
  });
  await page.goto("/src/overlay/index.html");
  await expect
    .poll(() => page.evaluate(() => window.overlayTest.count("overlay-done")))
    .toBeGreaterThan(0);
});

test("native mouse region follows the visible pill as the result grows", async ({
  page,
}) => {
  await expect
    .poll(() => page.evaluate(() => window.overlayTest.bounds()?.width))
    .toBe(172);
  await page.evaluate(() =>
    window.overlayTest.emit(
      "overlay-done",
      "A long transcription result that grows the pill and wraps onto another line.",
    ),
  );
  await expect
    .poll(() => page.evaluate(() => window.overlayTest.bounds()?.width ?? 0))
    .toBeGreaterThan(172);
  await expect
    .poll(async () =>
      page.evaluate(() => {
        const rect = document
          .querySelector(".recording-overlay")!
          .getBoundingClientRect();
        const bounds = window.overlayTest.bounds();
        return (
          !!bounds &&
          Math.abs(rect.width - bounds.width) < 1 &&
          Math.abs(rect.y - bounds.y) < 1
        );
      }),
    )
    .toBe(true);
});

test("finishing dictation preserves the clipboard; explicit Copy copies the result", async ({
  page,
}) => {
  await page.evaluate(() =>
    window.overlayTest.emit("show-overlay", "recording"),
  );
  await expect(page.locator(".recording-overlay")).toHaveClass(/fade-in/);
  await page.evaluate(() =>
    window.overlayTest.emit("overlay-done", "Привет Codex"),
  );
  await expect(page.locator(".streaming-text")).toHaveText("Привет Codex");
  await expect
    .poll(() => page.evaluate(() => window.overlayTest.clipboard()))
    .toBe("previous clipboard");
  await page.locator(".copy-button").click();
  await expect
    .poll(() => page.evaluate(() => window.overlayTest.clipboard()))
    .toBe("Привет Codex");
});

test("show does not overtake an immediately following done event", async ({
  page,
}) => {
  await page.evaluate(() => {
    window.overlayTest.emit("show-overlay", "recording");
    window.overlayTest.emit("overlay-done", "final result");
  });
  await expect(page.locator(".recording-overlay")).toHaveClass(/done/);
  await expect(page.locator(".streaming-text")).toHaveText("final result");
});

test("StrictMode leaves one listener per event", async ({ page }) => {
  for (const event of [
    "show-overlay",
    "hide-overlay",
    "mic-level",
    "streaming-text",
    "overlay-done",
  ]) {
    await expect
      .poll(() =>
        page.evaluate((name) => window.overlayTest.count(name), event),
      )
      .toBe(1);
  }
});

test("a new recording clears the previous result", async ({ page }) => {
  await page.evaluate(() =>
    window.overlayTest.emit("show-overlay", "recording"),
  );
  await expect(page.locator(".recording-overlay")).toHaveClass(/fade-in/);
  await page.evaluate(() =>
    window.overlayTest.emit("overlay-done", "old result"),
  );
  await expect(page.locator(".streaming-text")).toHaveText("old result");
  await page.evaluate(() =>
    window.overlayTest.emit("show-overlay", "recording"),
  );
  await expect(page.locator(".streaming-text")).toHaveCount(0);
  await expect(page.locator(".recording-overlay")).not.toHaveClass(/done/);
});
