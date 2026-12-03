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
    const response = await page.goto(site);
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
    await page.evaluate(() => navigator.clipboard.writeText(""));

    // eframe draws its controls in the canvas. The second message row sits
    // below the toolbar; Copy body is at the top right of the lower inspector.
    const bounds = await canvas.boundingBox();
    assert(bounds, "The ready canvas should have a visible bounding box");
    await canvas.click({ position: { x: 450, y: 164 } });
    await canvas.click({
      position: { x: bounds.width - 48, y: Math.round(bounds.height / 2) + 25 },
    });
    const clipboard = await page.evaluate(async () => {
      const deadline = performance.now() + 5_000;
      do {
        const text = await navigator.clipboard.readText();
        if (text) return text;
        await new Promise(requestAnimationFrame);
      } while (performance.now() < deadline);
      return "";
    });
    assert(clipboard, "Copy body did not put a payload on the clipboard");
    assert.deepEqual(JSON.parse(clipboard), {
      eventType: "order.allocated",
      orderId: "ORD-1002",
      destination: "orders",
      total: 94,
      currency: "USD",
    }, "Copy body should copy the selected order payload");
    console.log("Browser check passed: keyboard navigation and copying the selected WASM demo order");
  } finally {
    await browser.close();
  }
} finally {
  await server.stop(true);
}
