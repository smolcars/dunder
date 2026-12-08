import { For, Match, Show, Switch, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import {
  type AdminIdentity,
  type BoxOverviewResponse,
  type SessionResponse,
  getBoxOverview,
} from "./api.ts";
import { BoxActionsView } from "./BoxActionsView.tsx";
import { BoxOverviewView } from "./BoxOverviewView.tsx";
import { BoxPaymentsView } from "./BoxPaymentsView.tsx";
import { BoxStatisticsView } from "./BoxStatisticsView.tsx";
import { BoxUserDetailView } from "./BoxUserDetailView.tsx";
import { BoxUsersView } from "./BoxUsersView.tsx";
import { BoxWithdrawalsView } from "./BoxWithdrawalsView.tsx";
import { describeLoadError } from "./loadError.ts";
import {
  type BoxDashboardRoute,
  boxActionsHash,
  boxOverviewHash,
  boxPaymentsHash,
  boxStatisticsHash,
  boxUsersHash,
  boxWithdrawalsHash,
} from "./router.ts";
import { RequestGuard } from "./stale.ts";
import type { UnknownOutcomeStore } from "./unknownOutcomes.ts";

export interface BoxSectionProps {
  readonly route: BoxDashboardRoute;
  readonly actingAdmin: AdminIdentity;
  readonly unknownOutcomes: UnknownOutcomeStore;
  readonly onSessionUpdated: (session: SessionResponse) => void;
  readonly onLoaded: () => void;
  readonly onActingAdminMismatch: () => void;
}

type BoxConfigState =
  | { readonly enabled: false }
  | { readonly enabled: true; readonly custodialEnabled: boolean };

interface SubNavItem {
  readonly href: string;
  readonly label: string;
  readonly matches: (view: BoxDashboardRoute["view"]) => boolean;
}

export function BoxSection(props: BoxSectionProps) {
  const [boxConfig, setBoxConfig] = createSignal<BoxConfigState | null>(null);
  const [probeError, setProbeError] = createSignal<string | null>(null);
  const [probeTick, setProbeTick] = createSignal(0);

  const guard = new RequestGuard();
  onSettled(() => () => guard.dispose());

  const handleOverviewLoaded = (ov: BoxOverviewResponse): void => {
    setProbeError(null);
    if (!ov.enabled) {
      setBoxConfig({ enabled: false });
    } else {
      setBoxConfig({ enabled: true, custodialEnabled: ov.custodialEnabled });
    }
  };

  // When deep-linking directly to a sub-route (anything other than `#/box`), probe
  // `GET /admin/api/box/overview` once first so we know whether Lightning Box (and its
  // custodial inbox) are enabled before showing sub-navigation or issuing sub-route requests.
  createEffect(
    () => ({ view: props.route.view, config: boxConfig(), tick: probeTick() }),
    (state) => {
      if (state.view === "box-overview" || state.config !== null) {
        return;
      }
      const { stamp, signal } = guard.begin(`box-probe:${state.tick}`);
      setProbeError(null);
      getBoxOverview(signal).then(
        (ov) => {
          if (!guard.isCurrent(stamp)) {
            return;
          }
          handleOverviewLoaded(ov);
        },
        (err: unknown) => {
          if (!guard.isCurrent(stamp)) {
            return;
          }
          const msg = describeLoadError(err, "Failed to load Lightning Box status from Dunder.");
          if (msg !== null) {
            setProbeError(msg);
          }
        },
      );
    },
  );

  const subNavItems = createMemo<readonly SubNavItem[]>(() => {
    const cfg = boxConfig();
    if (cfg === null || !cfg.enabled) {
      return [];
    }
    const items: SubNavItem[] = [
      { href: boxOverviewHash(), label: "Overview", matches: (v) => v === "box-overview" },
      {
        href: boxUsersHash({}),
        label: "Users",
        matches: (v) => v === "box-users" || v === "box-user-detail",
      },
    ];
    if (cfg.custodialEnabled) {
      items.push(
        {
          href: boxPaymentsHash({}),
          label: "Payments",
          matches: (v) => v === "box-payments",
        },
        {
          href: boxWithdrawalsHash({}),
          label: "Withdrawals",
          matches: (v) => v === "box-withdrawals",
        },
      );
    }
    items.push(
      { href: boxActionsHash(null), label: "Actions", matches: (v) => v === "box-actions" },
      {
        href: boxStatisticsHash(30),
        label: "Statistics",
        matches: (v) => v === "box-statistics",
      },
    );
    return items;
  });

  const usersRoute = createMemo(() =>
    props.route.view === "box-users" ? props.route : null,
  );
  const userDetailId = createMemo(() =>
    props.route.view === "box-user-detail" ? props.route.id : null,
  );
  const paymentsRoute = createMemo(() =>
    props.route.view === "box-payments" ? props.route : null,
  );
  const withdrawalsRoute = createMemo(() =>
    props.route.view === "box-withdrawals" ? props.route : null,
  );
  const actionsRoute = createMemo(() =>
    props.route.view === "box-actions" ? props.route : null,
  );
  const statisticsRoute = createMemo(() =>
    props.route.view === "box-statistics" ? props.route : null,
  );

  const custodialEnabled = (): boolean => {
    const cfg = boxConfig();
    return cfg !== null && cfg.enabled && cfg.custodialEnabled;
  };

  return (
    <Show
      when={boxConfig() === null || boxConfig()!.enabled}
      fallback={
        <section class="panel">
          <p class="muted">Lightning Box is turned off in the configuration.</p>
        </section>
      }
    >
      <div>
        <Show when={subNavItems().length > 0}>
          <nav class="subnav" aria-label="Lightning Box sections">
            <For each={subNavItems()}>
              {(item) => (
                <a
                  href={item.href}
                  class={["subnav-item", { active: item.matches(props.route.view) }]}
                  aria-current={item.matches(props.route.view) ? "page" : undefined}
                >
                  {item.label}
                </a>
              )}
            </For>
          </nav>
        </Show>

        <Show
          when={props.route.view === "box-overview" || boxConfig() !== null}
          fallback={
            <Show
              when={probeError()}
              fallback={
                <section class="panel">
                  <p class="muted">Loading Lightning Box…</p>
                </section>
              }
            >
              {(msg) => (
                <section class="panel" role="alert">
                  <div class="alert alert-danger">
                    <span class="badge">Load failed</span>
                    <span class="alert-body">{msg()}</span>
                  </div>
                  <div class="panel-actions">
                    <button
                      type="button"
                      class="btn btn-primary btn-sm"
                      onClick={() => setProbeTick((n) => n + 1)}
                    >
                      Try again
                    </button>
                  </div>
                </section>
              )}
            </Show>
          }
        >
          <Switch>
            <Match when={props.route.view === "box-overview"}>
              <BoxOverviewView
                actingAdmin={props.actingAdmin}
                unknownOutcomes={props.unknownOutcomes}
                onSessionUpdated={props.onSessionUpdated}
                onActingAdminMismatch={props.onActingAdminMismatch}
                onOverviewLoaded={handleOverviewLoaded}
              />
            </Match>
            <Match when={usersRoute()}>
              {(r) => (
                <BoxUsersView
                  q={r().q}
                  beforeId={r().beforeId}
                  onLoaded={props.onLoaded}
                />
              )}
            </Match>
            <Match when={userDetailId()} keyed>
              {(id) => (
                <BoxUserDetailView
                  id={id}
                  custodialEnabled={custodialEnabled()}
                  actingAdmin={props.actingAdmin}
                  unknownOutcomes={props.unknownOutcomes}
                  onLoaded={props.onLoaded}
                  onActingAdminMismatch={props.onActingAdminMismatch}
                />
              )}
            </Match>
            <Match when={paymentsRoute()}>
              {(r) => (
                <Show
                  when={custodialEnabled()}
                  fallback={
                    <section class="panel">
                      <p class="muted">
                        The custodial inbox is turned off in the configuration.{" "}
                        <a href={boxOverviewHash()}>Return to Lightning Box overview</a>
                      </p>
                    </section>
                  }
                >
                  <BoxPaymentsView
                    state={r().state}
                    userId={r().userId}
                    beforeId={r().beforeId}
                    actingAdmin={props.actingAdmin}
                    unknownOutcomes={props.unknownOutcomes}
                    onLoaded={props.onLoaded}
                    onActingAdminMismatch={props.onActingAdminMismatch}
                  />
                </Show>
              )}
            </Match>
            <Match when={withdrawalsRoute()}>
              {(r) => (
                <Show
                  when={custodialEnabled()}
                  fallback={
                    <section class="panel">
                      <p class="muted">
                        The custodial inbox is turned off in the configuration.{" "}
                        <a href={boxOverviewHash()}>Return to Lightning Box overview</a>
                      </p>
                    </section>
                  }
                >
                  <BoxWithdrawalsView
                    state={r().state}
                    userId={r().userId}
                    beforeId={r().beforeId}
                    actingAdmin={props.actingAdmin}
                    unknownOutcomes={props.unknownOutcomes}
                    onLoaded={props.onLoaded}
                    onActingAdminMismatch={props.onActingAdminMismatch}
                  />
                </Show>
              )}
            </Match>
            <Match when={actionsRoute()}>
              {(r) => (
                <BoxActionsView
                  beforeId={r().beforeId}
                  custodialEnabled={custodialEnabled()}
                  onLoaded={props.onLoaded}
                />
              )}
            </Match>
            <Match when={statisticsRoute()}>
              {(r) => (
                <BoxStatisticsView
                  days={r().days}
                  custodialEnabled={custodialEnabled()}
                  onLoaded={props.onLoaded}
                />
              )}
            </Match>
          </Switch>
        </Show>
      </div>
    </Show>
  );
}
