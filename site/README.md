# Sift website

Install the Bun version in [`package.json`](package.json) (currently 1.4.5)
and [rustup](https://rustup.rs/). From the repository root:

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk --locked
cd site
bun install --frozen-lockfile
```

Run the commands below from `site/`.

## Develop

`bun run dev` serves the Angular landing page and Trunk's WASM demo at `/app/`.
Angular rebuilds the page after edits; refresh the browser to see them.
Restart the dev command after changing the Rust demo.

## Build and test

```sh
bun run build
bun ./node_modules/playwright/cli.js install --only-shell chromium
bun run test:browser
```

On Linux, add `--with-deps` to the Chromium install command if OS libraries
are missing. The build prerenders the landing page and writes the static
export to `site/out/`, including `app/index.html` and the WASM assets.

Build with `SITE_BASE_PATH=/project-name bun run build` to mount the output at a
subdirectory; use the same `SITE_BASE_PATH` when running the browser test.
Leave it unset for a root deployment. Serve directories with index files;
the demo has its own entry point and needs no fallback rewrite or server
runtime. The [Site workflow](../.github/workflows/site.yml) tests the export
and publishes it on GitHub Pages when GitHub Actions is the Pages source.
