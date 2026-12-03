import "@angular/compiler";
import { enableProdMode } from "@angular/core";
import { renderApplication } from "@angular/platform-server";
import bootstrap from "../.angular/prerender/main.server.js";

enableProdMode();
const index = Bun.file("out/index.html");
const html = await renderApplication(bootstrap, {
  document: await index.text(),
  url: `http://localhost${Bun.argv[2]}`,
  allowedHosts: ["localhost"],
});
await Bun.write(index, html);
