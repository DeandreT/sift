import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { chromium, type Locator, type Page } from "playwright";

// Serve the export at its build base path, including /sift/ on Pages.
const basePath = `${(process.env.SITE_BASE_PATH ?? "").replace(/\/$/, "")}/`;
const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(request) {
    const { pathname: requestedPath } = new URL(request.url);
    // Full Chromium checks for an origin-level favicon outside the export prefix.
    const pathname = requestedPath === "/favicon.ico" ? `${basePath}favicon.svg` : requestedPath;
    if (!pathname.startsWith(basePath)) return new Response(null, { status: 404 });

    const asset = pathname.slice(basePath.length) || "index.html";
    const file = Bun.file(join(import.meta.dir, "../out", asset.endsWith("/") ? `${asset}index.html` : asset));
    return await file.exists() ? new Response(file) : new Response(null, { status: 404 });
  },
});

try {
  const browser = await chromium.launch({ args: ["--enable-unsafe-swiftshader"] });
  try {
    const page = await browser.newPage({
      viewport: { width: 1440, height: 1000 },
      colorScheme: "light",
      reducedMotion: "reduce",
      permissions: ["clipboard-read", "clipboard-write"],
    });
    page.setDefaultTimeout(10_000);

    // Let the lazy iframe start at the top of the page, then hold WASM until
    // after the Workspace jump so startup cannot race this assertion.
    let releaseWasm!: () => void;
    const wasmGate = new Promise<void>((resolve) => { releaseWasm = resolve; });
    await page.route("**/*.wasm", async (route) => {
      await wasmGate;
      await route.continue();
    });

    const site = `http://127.0.0.1:${server.port}${basePath}`;
    const response = await page.goto(site, { waitUntil: "domcontentloaded" });
    assert.equal(response?.status(), 200, "The assembled site/out export must be served");
    await page.waitForFunction(() => {
      const iframe = document.querySelector<HTMLIFrameElement>(".demo-shell iframe");
      return iframe?.contentDocument?.readyState === "complete"
        && iframe.contentDocument.getElementById("loader") !== null;
    });

    const skipLink = page.getByRole("link", { name: "Skip to content" });
    await page.keyboard.press("Tab");
    assert(
      await skipLink.evaluate((link) =>
        link === document.activeElement && link.getBoundingClientRect().top >= 0),
      "The skip link should be on screen and receive the first Tab",
    );
    await page.keyboard.press("Enter");
    await page.waitForURL(`${site}#main`);
    await page.keyboard.press("Tab");
    await page.getByRole("main").locator(":focus").waitFor();

    const workspaceLink = page.getByRole("navigation", { name: "Primary navigation" })
      .getByRole("link", { name: "Workspace" });
    await workspaceLink.press("Enter");
    await page.waitForURL(`${site}#workspace`);
    const workspaceScroll = await page.evaluate(() => window.scrollY);
    assert(workspaceScroll > 0, "Workspace should have scrolled into view");
    releaseWasm();

    const demo = page.frameLocator('iframe[title="Interactive sift application demo"]');
    const canvas = demo.locator('#sift_canvas[data-sift-ready="true"]');
    await canvas.waitFor({ timeout: 30_000 });
    await demo.locator("#loader").waitFor({ state: "detached" });
    assert.equal(await page.evaluate(() => window.scrollY), workspaceScroll,
      "Demo startup should leave the page at Workspace");

    // eframe draws its controls in the canvas. Use the desktop layout and
    // read the selected message through the real Copy body control.
    const bounds = await canvas.boundingBox();
    assert(bounds, "The ready canvas should have a visible bounding box");
    const firstRowY = 224;
    const rowHeight = 21;
    const receiptHeight = 21;
    const click = async (x: number, y: number) => {
      await canvas.click({ position: { x, y } });
      // Let egui paint the menu or selection before clicking the next control.
      await page.evaluate(() => new Promise<void>((resolve) => {
        requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
      }));
    };
    const copySelected = async (step: string, afterSettlement = false) => {
      await page.evaluate(() => navigator.clipboard.writeText(""));
      // The inspector starts below the grid. The final seeded row is partly
      // clipped: one completion shrinks the grid by 10px and adds a receipt above it.
      const settlementOffset = afterSettlement ? receiptHeight - 10 : 0;
      await click(500, Math.round(bounds.height / 2) + 92 + settlementOffset);
      const clipboard = await page.evaluate(async () => {
        const deadline = performance.now() + 5_000;
        do {
          const text = await navigator.clipboard.readText();
          if (text) return text;
          await new Promise(requestAnimationFrame);
        } while (performance.now() < deadline);
        return "";
      });
      assert(clipboard, `${step}: Copy body did not put a payload on the clipboard`);
      return JSON.parse(clipboard);
    };

    const secondOrder = {
      eventType: "order.allocated",
      orderId: "ORD-1002",
      destination: "orders",
      total: 94,
      currency: "USD",
    };
    // The WASM canvas exposes no DOM dialog. Sample the empty lower namespace
    // panel: an egui modal dims it, but hovering or clearing message rows does not.
    const backdropBrightness = () => sampleBackdropBrightness(page, canvas);
    await click(bounds.width - 35, 11); // Reset to the seeded rows.
    await click(bounds.width - 102, 11); // Pause synthetic traffic.
    await click(450, firstRowY + rowHeight); // Second order.
    assert.deepEqual(await copySelected("Before receive"), secondOrder);

    await click(420, 121); // Receive with lock in Settlement.
    await click(450, firstRowY); // Select the first locked order.
    assert.equal((await copySelected("After receive with lock")).orderId, "ORD-1001");

    await click(781, 121); // Complete, to the right of Renew lock.
    await click(450, firstRowY + receiptHeight); // The next order must now be first.
    assert.deepEqual(await copySelected("After completing the first order", true), secondOrder);

    await click(bounds.width - 35, 11); // Reset.
    await click(bounds.width - 102, 11); // Pause.
    const undimmed = await backdropBrightness();
    await click(533, 148); // Request Purge from the Destructive row.
    assert((await backdropBrightness()) < undimmed - 15,
      "Purge must open a modal and dim the workspace before Escape");
    await page.keyboard.press("Escape"); // Dismiss the confirmation.
    await click(450, firstRowY + rowHeight);
    assert.deepEqual(await copySelected("After dismissing purge"), secondOrder);

    await verifyNarrowDemoFocus(browser, `${site}#workspace`);
    await verifyComposerAndTemplates(browser, `${site}app/`);
    console.log("Browser check passed: keyboard navigation, locked receive, settlement, purge cancellation, shared composer, and template import/export");
  } finally {
    await browser.close();
  }
} finally {
  await server.stop(true);
}

async function verifyNarrowDemoFocus(
  browser: Awaited<ReturnType<typeof chromium.launch>>,
  workspaceUrl: string,
) {
  const page = await browser.newPage({
    viewport: { width: 640, height: 900 },
    colorScheme: "light",
    reducedMotion: "reduce",
  });
  let releaseParent!: () => void;
  const parentGate = new Promise<void>((resolve) => { releaseParent = resolve; });
  const parentPath = new URL(workspaceUrl).pathname;
  let parentHeld = false;
  try {
    await page.route((url) => url.pathname.startsWith(`${parentPath}main-`) && url.pathname.endsWith(".js"),
      async (route) => {
        parentHeld = true;
        await parentGate;
        await route.continue();
      });
    await page.goto(workspaceUrl, { waitUntil: "commit" });
    const iframe = page.locator(".demo-shell iframe");
    await iframe.scrollIntoViewIfNeeded();
    const frame = page.frameLocator(".demo-shell iframe");
    const canvas = frame.locator("#sift_canvas[data-sift-ready='true']");
    const entry = page.getByRole("button", { name: "Enter demo" });
    const skip = page.getByRole("button", { name: "Skip demo" });
    const leave = page.getByRole("button", { name: "Leave demo" });
    // Load the prerendered child before the parent attaches listeners.
    await canvas.waitFor({ timeout: 30_000 });
    await page.waitForFunction(() => document.querySelector<HTMLIFrameElement>(".demo-shell iframe")
      ?.contentDocument?.readyState === "complete");
    assert(parentHeld, "The parent bundle must be held until the child has loaded");
    releaseParent();
    await page.waitForLoadState("load");

    for (const target of [entry, skip, leave, page.getByRole("link", { name: "Open full screen" })]) {
      const bounds = await target.boundingBox();
      assert(bounds && bounds.width >= 44 && bounds.height >= 44, "Desktop pane demo target must fit 44 × 44");
    }
    assert(await page.locator(".demo-actions").evaluate((el) => el.scrollWidth <= el.clientWidth));
    await entry.focus();
    await page.keyboard.press("Tab");
    assert(await skip.evaluate((element) => element === document.activeElement));
    await page.keyboard.press("Enter");
    assert(await page.getByRole("region", { name: "Workspace notes" })
      .evaluate((element) => element === document.activeElement));

    const enter = async (toolbarBelowFold = false) => {
      await entry.focus();
      if (toolbarBelowFold) {
        await iframe.evaluate((element) => {
          window.scrollBy(0, element.getBoundingClientRect().top - window.innerHeight + 18);
        });
        assert(await iframe.evaluate((element) => element.getBoundingClientRect().top > window.innerHeight - 36));
      } else {
        await entry.evaluate((element) => element.closest("figure")?.scrollIntoView({ block: "start" }));
      }
      const beforeEntry = await page.evaluate(() => window.scrollY);
      await page.keyboard.press("Enter");
      assert(await canvas.evaluate((element) => element === document.activeElement));
      await page.getByRole("status").filter({ hasText: "Keyboard in demo" }).waitFor();
      await page.waitForFunction(() => {
        const exit = document.querySelector(".demo-handoff")?.getBoundingClientRect();
        const toolbar = document.querySelector(".demo-shell iframe")?.getBoundingClientRect();
        return exit && toolbar && exit.top >= 0 && toolbar.top + 100 <= window.innerHeight;
      });
      await page.evaluate(() => new Promise<void>((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
      if (!toolbarBelowFold) {
        assert.equal(await page.evaluate(() => window.scrollY), beforeEntry,
          "Enter must keep the page in place when the handoff and toolbar are visible");
      }
    };
    await enter(true);
    await page.keyboard.press("Space");
    await frame.locator("canvas[aria-label$='Simulation paused']").waitFor();
    const entryFocused = page.locator(".demo-actions button:focus").filter({ hasText: "Enter demo" });
    await page.keyboard.press("Escape");
    await entryFocused.waitFor();

    // Keep the narrow-pane entry and Pause checks separate from the dialog
    // check, which uses the standard desktop toolbar and proves the modal opened.
    await page.setViewportSize({ width: 1440, height: 1000 });
    await enter();
    const undimmed = await sampleBackdropBrightness(page, canvas);
    await canvas.click({ position: { x: 315, y: 11 } });
    await page.evaluate(() => new Promise<void>((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    assert(await sampleBackdropBrightness(page, canvas) < undimmed - 10,
      "Appearance must be open before testing Escape");
    await page.keyboard.down("Escape");
    await page.evaluate(() => new Promise<void>((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    assert(await iframe.evaluate((element) => element === document.activeElement));
    assert(await sampleBackdropBrightness(page, canvas) > undimmed - 8,
      "The first Escape should dismiss Appearance without leaving the frame");
    await page.keyboard.down("Escape"); // Repeat the still-held key.
    await page.evaluate(() => new Promise<void>((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    assert(await iframe.evaluate((element) => element === document.activeElement),
      "Holding Escape after dismissing the dialog must not leave the demo");
    await page.keyboard.up("Escape");
    await page.keyboard.press("Escape");
    await entryFocused.waitFor();

    await enter();
    await page.keyboard.press("Space");
    await frame.locator("canvas[aria-label$='Simulation running']").waitFor();
    await leave.click();
    assert(await entry.evaluate((element) => element === document.activeElement));
  } finally {
    releaseParent();
    await page.close();
  }
}

async function sampleBackdropBrightness(page: Page, canvas: Locator): Promise<number> {
  const screenshot = await canvas.screenshot();
  return page.evaluate(async (png) => {
    const image = new Image();
    image.src = `data:image/png;base64,${png}`;
    await image.decode();
    const region = document.createElement("canvas");
    region.width = region.height = 4;
    const context = region.getContext("2d")!;
    context.drawImage(image, 16, Math.floor(image.height * 0.75), 4, 4, 0, 0, 4, 4);
    const pixels = context.getImageData(0, 0, 4, 4).data;
    const rgb = pixels.reduce((sum, value, index) => sum + (index % 4 === 3 ? 0 : value), 0);
    return rgb / (4 * 4 * 3);
  }, screenshot.toString("base64"));
}

async function verifyComposerAndTemplates(
  browser: Awaited<ReturnType<typeof chromium.launch>>,
  appUrl: string,
) {
  const page = await browser.newPage({
    viewport: { width: 1440, height: 1000 },
    colorScheme: "dark",
    reducedMotion: "reduce",
    acceptDownloads: true,
    permissions: ["clipboard-read", "clipboard-write"],
  });
  try {
    page.setDefaultTimeout(15_000);
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));
    page.on("console", (message) => {
      if (message.type() === "error") errors.push(`console.error: ${message.text()}`);
    });

    const response = await page.goto(appUrl, { waitUntil: "domcontentloaded" });
    assert.equal(response?.status(), 200, "The standalone /app/ demo must be served");
    const canvas = page.locator('#sift_canvas[data-sift-ready="true"]');
    await canvas.waitFor({ timeout: 30_000 });
    await page.locator("#loader").waitFor({ state: "detached" });

    const bounds = await canvas.boundingBox();
    assert(bounds, "The standalone demo canvas should have a visible bounding box");
    const waitFrames = async (frames = 6) => {
      await page.evaluate(
        (count) =>
          new Promise<void>((resolve) => {
            let left = count;
            const step = () => (--left <= 0 ? resolve() : requestAnimationFrame(step));
            requestAnimationFrame(step);
          }),
        frames,
      );
    };
    const click = async (x: number, y: number, frames = 6) => {
      await canvas.click({ position: { x, y } });
      await waitFrames(frames);
    };
    const readClipboardJson = async (step: string, x: number, y: number) => {
      await page.evaluate(() => navigator.clipboard.writeText(""));
      await click(x, y, 6);
      const clipboard = await page.evaluate(async () => {
        const deadline = performance.now() + 5_000;
        do {
          const text = await navigator.clipboard.readText();
          if (text) return text;
          await new Promise(requestAnimationFrame);
        } while (performance.now() < deadline);
        return "";
      });
      assert(clipboard, `${step}: Copy body did not put a payload on the clipboard`);
      return JSON.parse(clipboard);
    };

    // Reset and pause synthetic traffic for deterministic layout and counts.
    await click(bounds.width - 35, 12);
    await click(bounds.width - 102, 12);
    const undimmed = await sampleBackdropBrightness(page, canvas);

    // Export the selected message body and reusable .sift-message.json template.
    await click(467, 486, 8);
    const bodyDownloadPromise = page.waitForEvent("download");
    await click(510, 509, 4);
    const bodyDownload = await bodyDownloadPromise;
    assert.equal(bodyDownload.suggestedFilename(), "msg-000001.json");
    const bodyPath = await bodyDownload.path();
    assert(bodyPath, "Downloaded message body path must exist");
    assert.equal(JSON.parse(await readFile(bodyPath, "utf8")).orderId, "ORD-1001");

    await click(467, 486, 8);
    const templateDownloadPromise = page.waitForEvent("download");
    await click(510, 529, 4);
    const templateDownload = await templateDownloadPromise;
    assert.equal(templateDownload.suggestedFilename(), "msg-000001.sift-message.json");
    const templatePath = await templateDownload.path();
    assert(templatePath, "Downloaded message template path must exist");
    const templateRaw = await readFile(templatePath, "utf8");
    const template = JSON.parse(templateRaw);
    assert.equal(template.format, "sift-message");
    assert.equal(template.version, 3);
    assert.equal(template.message_id, "msg-000001");
    assert.equal(template.subject, "order.validated");
    assert.deepEqual(template.application_properties, [
      { name: "tenant", value: "northstar" },
      { name: "region", value: "westus2" },
      { name: "schemaVersion", value: { type: "int", value: 3 } },
    ]);

    // The resend and imported template both fill the composer with three property rows.
    const filledComposerToolbarY = 304;
    const filledComposerActionsY = 729;

    // Resend must open the shared prefilled composer and deliver a resent copy on Send.
    await click(535, 121, 8);
    assert(
      (await sampleBackdropBrightness(page, canvas)) < undimmed - 5,
      "Resend must open the shared composer modal and dim the workspace",
    );
    await click(466, filledComposerActionsY, 10); // Send the prefilled Resend draft
    assert(
      (await sampleBackdropBrightness(page, canvas)) > undimmed - 2,
      "Submitting the Resend composer must close the modal",
    );
    await page.mouse.move(450, 320);
    await page.mouse.wheel(0, 400);
    await waitFrames(6);
    await click(450, 476, 8); // 13th row (resent copy of ORD-1001)
    assert.equal(
      (await readClipboardJson("After sending Resend draft", 528, 507)).orderId,
      "ORD-1001",
    );

    // Reset back to 12 seeded rows before exercising Overview -> Send... and template import/export.
    await click(bounds.width - 35, 12);
    await click(bounds.width - 102, 12);

    // Open Send from the entity Overview tab and exercise malformed + valid
    // template upload, Save template download, payload upload, park/reopen, and send.
    await click(290, 60, 8); // Overview sub-page
    await click(1204, 93, 8); // Send...
    assert(
      (await sampleBackdropBrightness(page, canvas)) < undimmed - 5,
      "Send must open the shared composer modal",
    );

    const emptyToolbarY = 335;
    const badChooserPromise = page.waitForEvent("filechooser");
    await click(608, emptyToolbarY, 4); // Open template
    const badChooser = await badChooserPromise;
    await badChooser.setFiles({
      name: "broken.sift-message.json",
      mimeType: "application/json",
      buffer: Buffer.from("{not-valid-json"),
    });
    await waitFrames(10);
    assert(
      (await sampleBackdropBrightness(page, canvas)) < undimmed - 5,
      "Invalid template JSON must keep the composer open with an error instead of crashing",
    );

    const goodChooserPromise = page.waitForEvent("filechooser");
    await click(608, emptyToolbarY - 10, 4); // Open template (shifted up by inline error row)
    const goodChooser = await goodChooserPromise;
    await goodChooser.setFiles({
      name: "msg-000001.sift-message.json",
      mimeType: "application/json",
      buffer: Buffer.from(templateRaw, "utf8"),
    });
    await waitFrames(10);

    const composedDownloadPromise = page.waitForEvent("download");
    await click(725, filledComposerToolbarY, 4); // Save template
    const composedDownload = await composedDownloadPromise;
    assert.equal(composedDownload.suggestedFilename(), "message.sift-message.json");
    const composedPath = await composedDownload.path();
    assert(composedPath, "Composer template download path must exist");
    const composed = JSON.parse(await readFile(composedPath, "utf8"));
    assert.equal(composed.format, "sift-message");
    assert.equal(composed.version, template.version);
    assert.equal(composed.message_id, "msg-000001");
    assert.deepEqual(composed.application_properties, template.application_properties);

    const editedPayload = {
      eventType: "order.template_edited",
      orderId: "ORD-9999",
      destination: "orders",
      total: 420,
      currency: "USD",
    };
    const payloadChooserPromise = page.waitForEvent("filechooser");
    await click(492, filledComposerToolbarY, 4); // Open payload
    const payloadChooser = await payloadChooserPromise;
    await payloadChooser.setFiles({
      name: "edited-order.json",
      mimeType: "application/json",
      buffer: Buffer.from(JSON.stringify(editedPayload), "utf8"),
    });
    await waitFrames(10);

    // Park draft, verify modal closes, reopen from the top bar, then Send.
    await click(900, filledComposerActionsY, 8); // Set draft aside
    assert(
      (await sampleBackdropBrightness(page, canvas)) > undimmed - 2,
      "Set draft aside must close the composer modal",
    );
    await click(320, 12, 8); // Reopen send draft in top bar
    assert(
      (await sampleBackdropBrightness(page, canvas)) < undimmed - 5,
      "Reopen send draft must restore the composer modal",
    );
    await click(466, filledComposerActionsY, 10); // Send
    assert(
      (await sampleBackdropBrightness(page, canvas)) > undimmed - 2,
      "Send must submit the draft and close the modal",
    );

    // Switch back to Messages and verify the sent message arrived with the edited payload.
    await click(355, 60, 8); // Messages sub-page
    await page.mouse.move(450, 320);
    await page.mouse.wheel(0, 400);
    await waitFrames(6);
    await click(450, 476, 8); // 13th row (newly sent delivery)
    const delivered = await readClipboardJson("After sending imported template", 528, 507);
    assert.deepEqual(delivered, editedPayload);

    assert.deepEqual(errors, [], `Unexpected browser errors: ${errors.join("; ")}`);
  } finally {
    await page.close();
  }
}
