import { bootstrapApplication, provideClientHydration } from "@angular/platform-browser";
import { Home } from "./home";

declare const SIFT_PRERENDERED: boolean;

bootstrapApplication(Home, {
  providers: SIFT_PRERENDERED ? [provideClientHydration()] : [],
}).catch(console.error);
