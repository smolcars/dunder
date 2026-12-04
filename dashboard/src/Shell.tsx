import type { JSX } from "@solidjs/web";
import { For, createSignal, onSettled } from "solid-js";

import { formatDurationSecs } from "./amounts.ts";
import type { SessionResponse } from "./api.ts";
import type { DashboardRoute } from "./router.ts";

export interface ShellProps {
  readonly session: SessionResponse;
  readonly route: DashboardRoute;
  readonly loggingOut: boolean;
  readonly onLogout: () => void;
  readonly children: JSX.Element;
}

interface NavItem {
  readonly href: string;
  readonly label: string;
  readonly matches: (view: DashboardRoute["view"]) => boolean;
}

const NAV_ITEMS: readonly NavItem[] = [
  { href: "#/", label: "Overview", matches: (v) => v === "overview" },
  {
    href: "#/requests",
    label: "Requests",
    matches: (v) => v === "requests" || v === "request-detail",
  },
  {
    href: "#/open-attempts",
    label: "Open attempts",
    matches: (v) => v === "open-attempts" || v === "open-attempt-detail",
  },
  {
    href: "#/pending-channels",
    label: "Pending channels",
    matches: (v) => v === "pending-channels",
  },
  { href: "#/actions", label: "Actions", matches: (v) => v === "actions" },
  { href: "#/statistics", label: "Statistics", matches: (v) => v === "statistics" },
];

export function Shell(props: ShellProps) {
  const [nowSecs, setNowSecs] = createSignal(Math.floor(Date.now() / 1000));

  onSettled(() => {
    const id = setInterval(() => {
      setNowSecs(Math.floor(Date.now() / 1000));
    }, 1000);
    return () => clearInterval(id);
  });

  const idleLeftSecs = () => Math.max(0, props.session.idleExpiresAt - nowSecs());
  const sessionLeftSecs = () => Math.max(0, props.session.expiresAt - nowSecs());

  return (
    <div class="shell">
      <header class="topbar">
        <div class="topbar-inner">
          <div class="brand">
            <h1 class="brand-title">Dunder</h1>
            <span class="brand-sub">Admin</span>
          </div>
          <div class="session-bar">
            <span class="session-admin" title={props.session.admin.pubkey}>
              {props.session.admin.name}
            </span>
            <span class="session-timers">
              Idle {formatDurationSecs(idleLeftSecs())} · Session{" "}
              {formatDurationSecs(sessionLeftSecs())}
            </span>
            <button
              type="button"
              class="btn btn-sm"
              disabled={props.loggingOut}
              onClick={() => props.onLogout()}
            >
              {props.loggingOut ? "Logging out…" : "Log out"}
            </button>
          </div>
        </div>
      </header>

      <nav class="nav" aria-label="Dashboard sections">
        <div class="nav-inner">
          <For each={NAV_ITEMS}>
            {(item) => (
              <a
                href={item.href}
                class={["nav-item", { active: item.matches(props.route.view) }]}
                aria-current={item.matches(props.route.view) ? "page" : undefined}
              >
                {item.label}
              </a>
            )}
          </For>
          <span
            class="nav-item nav-disabled"
            aria-disabled="true"
            title="Not yet available (planned for M7c)"
          >
            Admins
            <span class="nav-tag">Soon</span>
          </span>
        </div>
      </nav>

      <main class="main">{props.children}</main>
    </div>
  );
}
