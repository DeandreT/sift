import { bootstrapApplication, type BootstrapContext, provideClientHydration } from "@angular/platform-browser";
import { provideServerRendering } from "@angular/platform-server";
import { Home } from "./home";

export default (context: BootstrapContext) =>
  bootstrapApplication(
    Home,
    {
      providers: [provideClientHydration(), provideServerRendering()],
    },
    context,
  );
