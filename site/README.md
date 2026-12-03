# Sift website

Use Bun 1.4.5 (see `packageManager`), the repository's Rust toolchain with the
`wasm32-unknown-unknown` target, and Trunk. A separate Node.js or npm install is
not needed.

From `site/`:

```sh
bun install --frozen-lockfile
bun run dev
bun run build
```

Development serves the Angular landing page and Trunk's WASM demo at `/app/`.
Angular watches the landing-page source; refresh the browser after edits.
Restart `dev` after changing the Rust demo. The production build prerenders
`/` and puts all deployable files in
`site/out`, including `app/index.html` and its WASM assets. No server runtime is
needed to host the export.

Build with `SITE_BASE_PATH=/project-name bun run build` to mount the output at a
subdirectory, or leave it unset for a root deployment. Serve the existing
directories as directory indexes; the demo has its own entry point and does not
need an Angular fallback rewrite.

To test the export, install Chromium with
`bun ./node_modules/playwright/cli.js install --only-shell chromium`, then run
`bun run test:browser` with the same `SITE_BASE_PATH` used for the build.
