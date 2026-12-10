import { afterNextRender, ChangeDetectionStrategy, Component, ElementRef, signal, viewChild } from "@angular/core";
import {
  LucideArrowRight,
  LucideBookOpen,
  LucideBoxes,
  LucideCodeXml,
  LucideDynamicIcon,
  LucideKeyRound,
  LucideLayers,
  LucideMaximize2,
  LucideRadio,
  LucideRotateCcw,
  LucideSearch,
  LucideShieldCheck,
  LucideTerminal,
  LucideWaypoints,
} from "@lucide/angular";

const capabilities = [
  {
    icon: LucideWaypoints,
    number: "01",
    title: "See the namespace",
    text: "Search queues, topics, subscriptions, and rules across multiple live connections. Runtime counts and status stay attached to the entity that owns them.",
  },
  {
    icon: LucideSearch,
    number: "02",
    title: "Read the payload",
    text: "Inspect JSON, XML, text, gzip, base64-wrapped, AMQP value, and binary bodies. Save exact payload bytes or reusable message templates from the native app.",
  },
  {
    icon: LucideRadio,
    number: "03",
    title: "Control the message",
    text: "Peek, receive, settle, defer, schedule, cancel, dead-letter, resend, or resubmit with the sequence numbers and lock state visible.",
  },
  {
    icon: LucideRotateCcw,
    number: "04",
    title: "Recover deliberately",
    text: "Purge and dead-letter resubmission run in cancellable background operations with live progress instead of freezing the workspace.",
  },
  {
    icon: LucideBoxes,
    number: "05",
    title: "Move definitions",
    text: "Export namespace entity descriptions to versioned JSON, then recreate missing entities or overwrite existing definitions in another namespace.",
  },
  {
    icon: LucideKeyRound,
    number: "06",
    title: "Keep secrets separate",
    text: "Profiles live in TOML. Connection strings live in the operating system credential store and fall back to memory when no keyring is available.",
  },
];

const layers = [
  {
    label: "Native UI",
    name: "sift",
    detail: "egui views and operator state",
  },
  {
    label: "Async boundary",
    name: "backend",
    detail: "typed commands, events, and cancellation",
  },
  {
    label: "Protocols",
    name: "mgmt + AMQP",
    detail: "ATOM/XML over HTTPS and Service Bus messaging",
  },
  {
    label: "Service",
    name: "Azure Service Bus",
    detail: "namespaces, entities, sessions, and messages",
  },
];

@Component({
  selector: "sift-home",
  imports: [
    LucideArrowRight,
    LucideBookOpen,
    LucideCodeXml,
    LucideDynamicIcon,
    LucideLayers,
    LucideMaximize2,
    LucideShieldCheck,
    LucideTerminal,
  ],
  templateUrl: "./home.html",
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class Home {
  protected readonly repository = "https://github.com/DeandreT/sift";
  protected readonly capabilities = capabilities;
  protected readonly layers = layers;
  protected readonly demoFocused = signal(false);
  protected readonly demoLoading = signal(false);
  private readonly demoFrame = viewChild.required<ElementRef<HTMLIFrameElement>>("demoFrame");
  private readonly demoEntry = viewChild.required<ElementRef<HTMLButtonElement>>("demoEntry");
  private readonly boundDemoDocuments = new WeakSet<Document>();

  constructor() {
    afterNextRender(() => {
      this.bindDemoFocus(this.demoFrame().nativeElement, this.demoEntry().nativeElement);
    });
  }

  protected bindDemoFocus(frame: HTMLIFrameElement, entry: HTMLButtonElement): void {
    const document = frame.contentDocument;
    if (!document || this.boundDemoDocuments.has(document)) return;
    this.boundDemoDocuments.add(document);
    frame.contentWindow?.addEventListener("focus", () => this.demoFocused.set(true));
    frame.contentWindow?.addEventListener("blur", () => this.demoFocused.set(false));
    document.addEventListener("sift-leave-demo", () => this.leaveDemo(entry));
  }

  protected enterDemo(frame: HTMLIFrameElement, handoff: HTMLElement): void {
    const canvas = frame.contentDocument?.querySelector<HTMLCanvasElement>(
      "#sift_canvas[data-sift-ready='true']",
    );
    if (!canvas) {
      this.demoLoading.set(true);
      return;
    }
    this.demoLoading.set(false);
    canvas.focus({ preventScroll: true });
    if (canvas.ownerDocument.activeElement === canvas) {
      // Allow for both compact toolbar rows below the exit instructions.
      const toolbarBottom = frame.getBoundingClientRect().top + 100;
      if (handoff.getBoundingClientRect().top < 0 || toolbarBottom > window.innerHeight) {
        handoff.scrollIntoView({ block: "start" });
      }
      canvas.dispatchEvent(new Event("sift-enter-demo"));
      this.demoFocused.set(true);
    }
  }

  protected leaveDemo(entry: HTMLButtonElement): void {
    entry.focus();
    this.demoFocused.set(false);
  }
}
