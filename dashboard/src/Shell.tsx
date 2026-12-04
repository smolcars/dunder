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

const PLANNED_NAV_ITEMS: readonly string[] = [
  "Requests",
  "Open attempts",
  "Pending channels",
  "Actions",
  "Admins",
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
          <a
            href="#/"
            class={["nav-item", { active: props.route.view === "overview" }]}
            aria-current={props.route.view === "overview" ? "page" : undefined}
          >
            Overview
          </a>
          <For each={PLANNED_NAV_ITEMS}>
            {(label) => (
              <span
                class="nav-item nav-disabled"
                aria-disabled="true"
                title="Not yet available (planned for M7b)"
              >
                {label}
                <span class="nav-tag">Soon</span>
              </span>
            )}
          </For>
        </div>
      </nav>

      <main class="main">{props.children}</main>
    </div>
  );
}
