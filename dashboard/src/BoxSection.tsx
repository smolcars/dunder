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

interface SubNavItem {
  readonly href: string;
  readonly label: string;
  readonly matches: (view: BoxDashboardRoute["view"]) => boolean;
}

const SUB_NAV_ITEMS: readonly SubNavItem[] = [
  { href: boxOverviewHash(), label: "Overview", matches: (v) => v === "box-overview" },
  {
    href: boxUsersHash({}),
    label: "Users",
    matches: (v) => v === "box-users" || v === "box-user-detail",
  },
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
  { href: boxActionsHash(null), label: "Actions", matches: (v) => v === "box-actions" },
  {
    href: boxStatisticsHash(30),
    label: "Statistics",
    matches: (v) => v === "box-statistics",
  },
];

export function BoxSection(props: BoxSectionProps) {
  const [boxEnabled, setBoxEnabled] = createSignal<boolean | null>(null);
  const [probeError, setProbeError] = createSignal<string | null>(null);
  const [probeTick, setProbeTick] = createSignal(0);
  const [checkingAgain, setCheckingAgain] = createSignal(false);

  const guard = new RequestGuard();
  onSettled(() => () => guard.dispose());

  const handleOverviewLoaded = (ov: BoxOverviewResponse): void => {
    setProbeError(null);
    setCheckingAgain(false);
    setBoxEnabled(ov.enabled);
  };

  const checkAgain = (): void => {
    if (checkingAgain()) {
      return;
    }
    const { stamp, signal } = guard.begin("box-check-again");
    setCheckingAgain(true);
    setProbeError(null);
    getBoxOverview(signal).then(
      (ov) => {
        if (!guard.isCurrent(stamp)) {
          return;
        }
        handleOverviewLoaded(ov);
        if (!ov.enabled) {
          props.onLoaded();
        }
      },
      (err: unknown) => {
        if (!guard.isCurrent(stamp)) {
          return;
        }
        setCheckingAgain(false);
        const msg = describeLoadError(err, "Failed to load Lightning Box status from Dunder.");
        if (msg !== null) {
          setProbeError(msg);
        }
      },
    );
  };

  const recheckEnabled = (): void => {
    const { stamp, signal } = guard.begin("box-recheck");
    getBoxOverview(signal).then(
      (ov) => {
        if (guard.isCurrent(stamp)) {
          handleOverviewLoaded(ov);
        }
      },
      () => {
        // Keep the sub-page's own error on screen if the overview check fails.
      },
    );
  };

  // When deep-linking directly to a sub-route (anything other than `#/box`), probe
  // `GET /admin/api/box/overview` once first so we know whether Lightning Box is enabled
  // before showing sub-navigation or issuing sub-route requests.
  createEffect(
    () => ({ view: props.route.view, enabled: boxEnabled(), tick: probeTick() }),
    (state) => {
      if (state.view === "box-overview" || state.enabled !== null) {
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

  return (
    <Show
      when={boxEnabled() !== false}
      fallback={
        <section class="panel">
          <div class="action-trigger-row">
            <span class="muted">Lightning Box is turned off in the configuration.</span>
            <button
              type="button"
              class="btn btn-sm"
              disabled={checkingAgain()}
              onClick={checkAgain}
            >
              {checkingAgain() ? "Checking…" : "Check again"}
            </button>
          </div>
          <Show when={probeError()}>
            {(msg) => (
              <div class="alert alert-danger panel-actions" role="alert">
                <span class="badge">Load failed</span>
                <span class="alert-body">{msg()}</span>
              </div>
            )}
          </Show>
        </section>
      }
    >
      <div>
        <Show when={boxEnabled() === true}>
          <nav class="subnav" aria-label="Lightning Box sections">
            <For each={SUB_NAV_ITEMS}>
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
          when={props.route.view === "box-overview" || boxEnabled() === true}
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
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
            <Match when={userDetailId()} keyed>
              {(id) => (
                <BoxUserDetailView
                  id={id}
                  actingAdmin={props.actingAdmin}
                  unknownOutcomes={props.unknownOutcomes}
                  onLoaded={props.onLoaded}
                  onActingAdminMismatch={props.onActingAdminMismatch}
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
            <Match when={paymentsRoute()}>
              {(r) => (
                <BoxPaymentsView
                  state={r().state}
                  userId={r().userId}
                  beforeId={r().beforeId}
                  actingAdmin={props.actingAdmin}
                  unknownOutcomes={props.unknownOutcomes}
                  onLoaded={props.onLoaded}
                  onActingAdminMismatch={props.onActingAdminMismatch}
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
            <Match when={withdrawalsRoute()}>
              {(r) => (
                <BoxWithdrawalsView
                  state={r().state}
                  userId={r().userId}
                  beforeId={r().beforeId}
                  actingAdmin={props.actingAdmin}
                  unknownOutcomes={props.unknownOutcomes}
                  onLoaded={props.onLoaded}
                  onActingAdminMismatch={props.onActingAdminMismatch}
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
            <Match when={actionsRoute()}>
              {(r) => (
                <BoxActionsView
                  beforeId={r().beforeId}
                  onLoaded={props.onLoaded}
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
            <Match when={statisticsRoute()}>
              {(r) => (
                <BoxStatisticsView
                  days={r().days}
                  onLoaded={props.onLoaded}
                  onNotFound={recheckEnabled}
                />
              )}
            </Match>
          </Switch>
        </Show>
      </div>
    </Show>
  );
}
