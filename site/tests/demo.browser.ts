import assert from "node:assert/strict";
import { join } from "node:path";
import { chromium } from "playwright";

// Serve the export at its build base path, including /sift/ on Pages.
const basePath = `${(process.env.SITE_BASE_PATH ?? "").replace(/\/$/, "")}/`;
const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(request) {
    const { pathname } = new URL(request.url);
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
    const firstRowY = 208;
    const rowHeight = 21;
    const click = async (x: number, y: number) => {
      await canvas.click({ position: { x, y } });
      // Let egui paint the menu or selection before clicking the next control.
      await page.evaluate(() => new Promise<void>((resolve) => {
        requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
      }));
    };
    const copySelected = async (step: string, rowsRemoved = 0) => {
      await page.evaluate(() => navigator.clipboard.writeText(""));
      // Copy body follows the content type, below the grouped toolbar and
      // message summary. The inspector moves up a row after completion.
      await click(510, Math.round(bounds.height / 2) + 88 - rowsRemoved * rowHeight);
      const clipboard = await page.evaluate(async () => {
        const deadline = performance.now() + 5_000;
        do {
          const text = await navigator.clipboard.readText();
          if (text) return text;
          await new Promise(requestAnimationFrame);
        } while (performance.now() < deadline);
        return "";
      });
      if (!clipboard && process.env.GITHUB_ACTIONS) {
        const image = (await canvas.screenshot({ type: "jpeg", quality: 65 })).toString("base64");
        for (const line of image.match(/.{1,2048}/g) ?? []) console.log(`SIFT_CANVAS ${line}`);
      }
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
    const backdropBrightness = async () => {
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
    };
    await click(bounds.width - 35, 11); // Reset to the seeded rows.
    await click(bounds.width - 102, 11); // Pause synthetic traffic.
    await click(450, firstRowY + rowHeight); // Second order.
    assert.deepEqual(await copySelected("Before receive"), secondOrder);

    await click(420, 112); // Receive with lock in Settlement.
    await click(450, firstRowY); // Select the first locked order.
    assert.equal((await copySelected("After receive with lock")).orderId, "ORD-1001");

    await click(515, 112); // Complete the selected lock in Settlement.
    await click(450, firstRowY); // The next order must now be first.
    assert.deepEqual(await copySelected("After completing the first order", 1), secondOrder);

    await click(bounds.width - 35, 11); // Reset.
    await click(bounds.width - 102, 11); // Pause.
    const undimmed = await backdropBrightness();
    await click(515, 133); // Request Purge from the Destructive row.
    assert((await backdropBrightness()) < undimmed - 15,
      "Purge must open a modal and dim the workspace before Escape");
    await page.keyboard.press("Escape"); // Dismiss the confirmation.
    await click(450, firstRowY + rowHeight);
    assert.deepEqual(await copySelected("After dismissing purge"), secondOrder);
    console.log("Browser check passed: keyboard navigation, locked receive, settlement, and purge cancellation");
  } finally {
    await browser.close();
  }
} finally {
  await server.stop(true);
}
