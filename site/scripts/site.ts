import { mkdir } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const site = fileURLToPath(new URL("../", import.meta.url));
const demo = fileURLToPath(new URL("../../crates/web-demo/", import.meta.url));
const demoDist = fileURLToPath(new URL("../.angular/demo/", import.meta.url));
const angular = fileURLToPath(new URL("../node_modules/@angular/cli/bin/ng.js", import.meta.url));
const [mode, ...args] = Bun.argv.slice(2);

if (mode !== "build" && mode !== "dev") {
  throw new Error("Expected build or dev.");
}

const prefix = process.env.SITE_BASE_PATH ?? "";
if (!/^(?:\/[a-zA-Z0-9._~%-]+)*\/?$/.test(prefix) || prefix.split("/").some((part) => part === "." || part === "..")) {
  throw new Error("SITE_BASE_PATH must be a path such as / or /project-name, not a URL.");
}
const baseHref = `${prefix.replace(/\/$/, "")}/`;

function run(argv: string[], cwd: string, stdout: "inherit" | "ignore" = "inherit") {
  const result = Bun.spawnSync(argv, { cwd, stdio: ["inherit", stdout, "inherit"] });
  if (!result.success) {
    process.exit(result.exitCode || 1);
  }
}

if (!Bun.which("trunk")) {
  throw new Error("Trunk is required to bundle the WASM demo: https://trunkrs.dev/");
}

run(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], demo, "ignore");
// Older Trunk versions need the parent of --dist to exist on a fresh checkout.
await mkdir(new URL("../.angular/", import.meta.url), { recursive: true });
run(["trunk", "build", "--release", "--dist", demoDist, "--public-url", "./"], demo);

// Older Trunk releases prepend a slash to "./"; keep all demo assets relative
// to /app/ (or the corresponding GitHub Pages subdirectory).
const demoIndex = Bun.file(`${demoDist}index.html`);
const html = await demoIndex.text();
const relativeHtml = html.replace(/(['"])\/\.\//g, "$1./");
if (relativeHtml !== html) {
  await Bun.write(demoIndex, relativeHtml);
}

if (mode === "build") {
  run([process.execPath, "--bun", angular, "build", "--base-href", baseHref], site);
  // Angular CLI's built-in prerenderer uses a Node-specific in-memory loader.
  // Compile the same Angular template, then render the one site route with Bun.
  run(
    [
      process.execPath,
      "--bun",
      "node_modules/@angular/compiler-cli/bundles/src/bin/ngc.js",
      "-p",
      "tsconfig.json",
      "--outDir",
      ".angular/prerender",
    ],
    site,
  );
  run([process.execPath, "scripts/prerender.ts", baseHref], site);
  console.log("Prerendered / to site/out/index.html");
  process.exit(0);
}

const {
  values: { port = "4200" },
} = parseArgs({ args, options: { port: { type: "string" } } });
const devOutput = fileURLToPath(new URL("../.angular/dev/", import.meta.url));
// Serve the Angular watch build directly: Vite's dev server can stall under Bun.
const server = Bun.serve({
  hostname: "127.0.0.1",
  port: Number(port),
  async fetch(request) {
    const { pathname } = new URL(request.url);
    const file = Bun.file(`${devOutput}${pathname}${pathname.endsWith("/") ? "index.html" : ""}`);
    if (await file.exists()) {
      return new Response(file, { headers: { "Cache-Control": "no-store" } });
    }
    return pathname === "/"
      ? new Response("Building the site. Refresh after Angular finishes.", { status: 503 })
      : new Response(null, { status: 404 });
  },
});
console.log(`Local: ${server.url}`);
const child = Bun.spawn([process.execPath, "--bun", angular, "build", "--configuration", "development", "--watch"], {
  cwd: site,
  stdio: ["inherit", "inherit", "inherit"],
});

// Stop the Angular watcher when the launcher receives a stop signal.
process.on("SIGINT", () => child.kill("SIGINT"));
process.on("SIGTERM", () => child.kill("SIGTERM"));
const status = await child.exited;
await server.stop(true);
process.exit(status);
