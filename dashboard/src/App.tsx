import { Match, Show, Switch, createMemo, createSignal, onSettled } from "solid-js";

import { ActionsView } from "./ActionsView.tsx";
import { AdminsView } from "./AdminsView.tsx";
import { BoxSection } from "./BoxSection.tsx";
import {
  ApiError,
  type LoginCompleteAuthenticatedResponse,
  type SessionResponse,
  classifyApiError,
  getSession,
  hasInFlightWriteForEpoch,
  inFlightWriteCountForEpoch,
  logout,
  setSessionEpochProvider,
  setUnauthorizedHandler,
  subscribeInFlightWrites,
} from "./api.ts";
import { LoginView } from "./LoginView.tsx";
import { OpenAttemptDetailView } from "./OpenAttemptDetailView.tsx";
import { OpenAttemptsView } from "./OpenAttemptsView.tsx";
import { OverviewView } from "./OverviewView.tsx";
import { PendingChannelsView } from "./PendingChannelsView.tsx";
import { RequestDetailView } from "./RequestDetailView.tsx";
import { RequestsView } from "./RequestsView.tsx";
import {
  type DashboardRoute,
  isBoxRoute,
  parseHashRoute,
  routeToHash,
  routesEqual,
} from "./router.ts";
import {
  describeLogoutNotice,
  describeSessionEndedNotice,
  describeSessionRestartNotice,
  judgeSessionAnswer,
} from "./session.ts";
import { type SelfRemovalOutcomeKind, SessionAuthGuard } from "./sessionGuard.ts";
import { Shell } from "./Shell.tsx";
import { StatisticsView } from "./StatisticsView.tsx";
import { UnknownOutcomeStore } from "./unknownOutcomes.ts";

type AuthState =
  | { readonly kind: "checking" }
  | { readonly kind: "unauthenticated"; readonly notice: string | null }
  | { readonly kind: "config_error"; readonly title: string; readonly message: string }
  | {
      readonly kind: "authenticated";
      readonly session: SessionResponse;
      readonly unknownOutcomes: UnknownOutcomeStore;
    };

export function App() {
  const [auth, setAuth] = createSignal<AuthState>({ kind: "checking" });
  const [route, setRoute] = createSignal<DashboardRoute>(
    parseHashRoute(window.location.hash),
  );
  const [loggingOut, setLoggingOut] = createSignal(false);
  const [logoutError, setLogoutError] = createSignal<string | null>(null);
  const [sessionNotice, setSessionNotice] = createSignal<string | null>(null);
  const [navBlockedNotice, setNavBlockedNotice] = createSignal<string | null>(null);

  // Tracks the session epoch and any in-flight self-removal so a late `401` cannot touch a
  // newer session or clobber the self-removal outcome.
  const sessionGuard = new SessionAuthGuard();
  let unknownOutcomes = new UnknownOutcomeStore();
  let deadlinesRequest: AbortController | null = null;
  let beforeUnloadRegistered = false;

  const onBeforeUnload = (event: BeforeUnloadEvent): void => {
    if (hasInFlightWriteForEpoch(sessionGuard.currentEpoch())) {
      event.preventDefault();
    }
  };

  const syncInFlightWriteState = (): void => {
    const active = hasInFlightWriteForEpoch(sessionGuard.currentEpoch());
    if (active && !beforeUnloadRegistered) {
      window.addEventListener("beforeunload", onBeforeUnload);
      beforeUnloadRegistered = true;
    } else if (!active && beforeUnloadRegistered) {
      window.removeEventListener("beforeunload", onBeforeUnload);
      beforeUnloadRegistered = false;
    }
    if (!active) {
      setNavBlockedNotice(null);
    }
  };

  const retireUnknownOutcomes = (): number => {
    const dropped = unknownOutcomes.retire();
    unknownOutcomes = new UnknownOutcomeStore();
    return dropped;
  };

  // Called wherever the session on screen ends or is replaced.
  const nextSessionEpoch = (): number => {
    deadlinesRequest?.abort();
    deadlinesRequest = null;
    retireUnknownOutcomes();
    const epoch = sessionGuard.advanceEpoch();
    syncInFlightWriteState();
    return epoch;
  };

  const showUnauthenticated = (notice: string): void => {
    deadlinesRequest?.abort();
    deadlinesRequest = null;
    retireUnknownOutcomes();
    syncInFlightWriteState();
    setLogoutError(null);
    setSessionNotice(null);
    setAuth({ kind: "unauthenticated", notice });
  };

  // `answeredWrite`: the request that got the `401` is itself a write in flight (it is
  // answered now, and refused). Any other write still in flight under that session will
  // get its answer after the view that sent it has gone, so the login notice says so.
  const handleUnauthorizedForEpoch = (requestEpoch: number, answeredWrite = false): void => {
    const otherWrites = inFlightWriteCountForEpoch(requestEpoch) - (answeredWrite ? 1 : 0);
    const notice = sessionGuard.handleUnauthorized(requestEpoch);
    if (notice !== null) {
      showUnauthenticated(describeSessionEndedNotice(notice, otherWrites > 0));
    }
  };

  const handleSelfRemovalStart = (): number => {
    deadlinesRequest?.abort();
    deadlinesRequest = null;
    return sessionGuard.beginSelfRemoval();
  };

  const handleSelfRemovalFinish = (
    requestEpoch: number,
    outcomeKind: SelfRemovalOutcomeKind,
  ): boolean => {
    const notice = sessionGuard.finishSelfRemoval(requestEpoch, outcomeKind);
    if (notice !== null) {
      showUnauthenticated(notice);
      return true;
    }
    return false;
  };

  const handleActingAdminMismatch = (): void => {
    if (auth().kind !== "authenticated") {
      return;
    }
    const notice = describeSessionRestartNotice({
      cause: "acting-admin-mismatch",
      adminChanged: true,
      writeInFlight: hasInFlightWriteForEpoch(sessionGuard.currentEpoch()),
      droppedUnknownCount: unknownOutcomes.size(),
    });
    setSessionNotice(notice);
    void checkSession();
  };

  const checkSession = async (): Promise<void> => {
    const epoch = nextSessionEpoch();
    setLogoutError(null);
    setAuth({ kind: "checking" });
    try {
      const session = await getSession(undefined, false);
      if (epoch !== sessionGuard.currentEpoch()) {
        return;
      }
      setAuth({ kind: "authenticated", session, unknownOutcomes });
    } catch (err) {
      if (epoch !== sessionGuard.currentEpoch()) {
        return;
      }
      if (err instanceof ApiError) {
        const action = classifyApiError(err);
        if (action.kind === "unauthorized") {
          const carried = sessionNotice();
          setSessionNotice(null);
          setAuth({ kind: "unauthenticated", notice: carried });
          return;
        }
        if (action.kind === "config_error") {
          setSessionNotice(null);
          setAuth({
            kind: "config_error",
            title: action.title,
            message: action.message,
          });
          return;
        }
        setSessionNotice(null);
        setAuth({ kind: "unauthenticated", notice: action.message });
        return;
      }
      setSessionNotice(null);
      setAuth({
        kind: "unauthenticated",
        notice: "Could not verify session with Dunder.",
      });
    }
  };

  onSettled(() => {
    setSessionEpochProvider(() => sessionGuard.currentEpoch());
    setUnauthorizedHandler(handleUnauthorizedForEpoch);
    const unsubscribeInFlight = subscribeInFlightWrites(syncInFlightWriteState);

    const onHashChange = (): void => {
      const next = parseHashRoute(window.location.hash);
      const current = route();
      if (routesEqual(current, next)) {
        return;
      }
      if (
        auth().kind === "authenticated" &&
        hasInFlightWriteForEpoch(sessionGuard.currentEpoch())
      ) {
        window.history.replaceState(window.history.state, "", routeToHash(current));
        setNavBlockedNotice(
          "An action is being sent. You can leave this page once its answer has arrived.",
        );
        return;
      }
      setNavBlockedNotice(null);
      setRoute(next);
    };
    window.addEventListener("hashchange", onHashChange);

    void checkSession();

    return () => {
      unsubscribeInFlight();
      if (beforeUnloadRegistered) {
        window.removeEventListener("beforeunload", onBeforeUnload);
        beforeUnloadRegistered = false;
      }
      setSessionEpochProvider(null);
      setUnauthorizedHandler(null);
      window.removeEventListener("hashchange", onHashChange);
    };
  });

  const handleAuthenticated = (resp: LoginCompleteAuthenticatedResponse): void => {
    nextSessionEpoch();
    setLogoutError(null);
    setSessionNotice(null);
    setAuth({
      kind: "authenticated",
      session: {
        status: "OK",
        admin: resp.admin,
        createdAt: resp.createdAt,
        lastSeenAt: resp.createdAt,
        expiresAt: resp.expiresAt,
        idleExpiresAt: resp.idleExpiresAt,
      },
      unknownOutcomes,
    });
  };

  // The one place where an answer about the session reaches a signed-in page. Answers can
  // cross (the overview asks on every refresh, the other pages once after a load), and the
  // cookie is shared by every tab of the browser.
  const adoptSession = (session: SessionResponse): void => {
    const a = auth();
    if (a.kind !== "authenticated") {
      return;
    }
    switch (judgeSessionAnswer(a.session, session)) {
      case "current":
        setAuth({ kind: "authenticated", session, unknownOutcomes: a.unknownOutcomes });
        return;
      case "older":
        // Read before what is shown: it would move the idle deadline back.
        return;
      case "different": {
        // Another tab signed in. What is on screen was loaded under the earlier session:
        // drop it and start again under the one the browser has now.
        const notice = describeSessionRestartNotice({
          cause: "session-answer",
          adminChanged: session.admin.pubkey !== a.session.admin.pubkey,
          writeInFlight: hasInFlightWriteForEpoch(sessionGuard.currentEpoch()),
          droppedUnknownCount: unknownOutcomes.size(),
        });
        // Nothing to say about this restart: leave a notice from an earlier one in place.
        if (notice !== null) {
          setSessionNotice(notice);
        }
        void checkSession();
        return;
      }
    }
  };

  // Every load of a page counts as activity on the server and moves the idle deadline, but
  // only the overview asks for the session itself. After any other page has loaded, ask
  // once, so the countdown in the header shows the server's deadline and not an old one.
  // This runs only after a load the admin started (opening a page, a filter, "Refresh"),
  // never on a timer, so it cannot keep an unattended session alive.
  const refreshSessionDeadlines = (): void => {
    if (auth().kind !== "authenticated") {
      return;
    }
    deadlinesRequest?.abort();
    const controller = new AbortController();
    deadlinesRequest = controller;
    const epoch = sessionGuard.currentEpoch();
    // This request can outlive the session it was sent under (the views' own requests are
    // aborted when the signed-in view goes; this one belongs to no view). So its answers,
    // Dunder's "no session" answer included, count only while that session is on screen:
    // a late one must not sign a new login out, and a `401` while self-removal is in flight
    // is routed through `sessionGuard`.
    const stillCurrent = (): boolean =>
      epoch === sessionGuard.currentEpoch() && !controller.signal.aborted;
    getSession(controller.signal, false).then(
      (session) => {
        if (stillCurrent()) {
          adoptSession(session);
        }
      },
      (err: unknown) => {
        // After any failure other than "no session" the countdown stays as it was; the
        // next load asks again.
        if (
          stillCurrent() &&
          err instanceof ApiError &&
          classifyApiError(err).kind === "unauthorized"
        ) {
          handleUnauthorizedForEpoch(epoch);
        }
      },
    );
  };

  // "Logged out." is shown only when Dunder itself says so: its success answer, or its own
  // `UNAUTHORIZED` answer (there is no session). After anything else (a rate limit, a
  // network error, an answer from a proxy) it is not known whether the request reached
  // Dunder, so the page claims neither: it stays as it is and says the log out is not
  // confirmed. If the session did end, the next request shows the login view.
  const handleLogout = async (): Promise<void> => {
    // An answer about the session that arrives from here on is about one being ended.
    deadlinesRequest?.abort();
    deadlinesRequest = null;
    const logoutEpoch = sessionGuard.currentEpoch();
    const hadInFlightWriteAtStart = hasInFlightWriteForEpoch(logoutEpoch);
    setLoggingOut(true);
    setLogoutError(null);
    let ended = false;
    let failure = "Could not reach Dunder.";
    try {
      await logout();
      ended = true;
    } catch (err) {
      if (err instanceof ApiError) {
        const action = classifyApiError(err);
        ended = action.kind === "unauthorized";
        failure = action.message;
      }
    }
    setLoggingOut(false);
    if (sessionGuard.currentEpoch() !== logoutEpoch) {
      // The session on screen ended or was replaced while the log out was under way (a
      // `401` on another request, a new login): what is shown now is not about this log
      // out, and its notice may say more than "Logged out."
      return;
    }
    if (ended) {
      const writeWasInFlight =
        hadInFlightWriteAtStart || hasInFlightWriteForEpoch(logoutEpoch);
      nextSessionEpoch();
      setSessionNotice(null);
      setAuth({
        kind: "unauthenticated",
        notice: describeLogoutNotice(writeWasInFlight),
      });
    } else {
      setLogoutError(`Log out is not confirmed: you may still be signed in. ${failure}`);
    }
  };

  const configErrorState = createMemo(() => {
    const a = auth();
    return a.kind === "config_error" ? a : null;
  });

  const unauthState = createMemo(() => {
    const a = auth();
    return a.kind === "unauthenticated" ? a : null;
  });

  const authenticatedState = createMemo(() => {
    const a = auth();
    return a.kind === "authenticated" ? a : null;
  });

  const requestsRoute = createMemo(() => {
    const r = route();
    return r.view === "requests" ? r : null;
  });

  const requestDetailId = createMemo(() => {
    const r = route();
    return r.view === "request-detail" ? r.id : null;
  });

  const openAttemptsRoute = createMemo(() => {
    const r = route();
    return r.view === "open-attempts" ? r : null;
  });

  const openAttemptDetailId = createMemo(() => {
    const r = route();
    return r.view === "open-attempt-detail" ? r.id : null;
  });

  const actionsRoute = createMemo(() => {
    const r = route();
    return r.view === "actions" ? r : null;
  });

  const statisticsRoute = createMemo(() => {
    const r = route();
    return r.view === "statistics" ? r : null;
  });

  const boxRoute = createMemo(() => {
    const r = route();
    return isBoxRoute(r) ? r : null;
  });

  const notFoundRoute = createMemo(() => {
    const r = route();
    return r.view === "not-found" ? r : null;
  });

  return (
    <Switch>
      <Match when={auth().kind === "checking"}>
        <div class="login-wrap">
          <main class="login-card">
            <h1 class="login-title">Dunder Admin</h1>
            <p class="muted">Checking session…</p>
          </main>
        </div>
      </Match>

      <Match when={configErrorState()}>
        {(err) => (
          <div class="login-wrap">
            <main class="login-card">
              <h1 class="login-title">Dunder Admin</h1>
              <div class="alert alert-danger" role="alert">
                <span class="badge">Configuration</span>
                <div class="alert-body">
                  <div class="alert-title">{err().title}</div>
                  <div>{err().message}</div>
                </div>
              </div>
              <div class="login-actions">
                <button
                  type="button"
                  class="btn btn-primary"
                  onClick={() => void checkSession()}
                >
                  Retry
                </button>
              </div>
            </main>
          </div>
        )}
      </Match>

      <Match when={unauthState()}>
        {(unauth) => (
          <LoginView
            notice={unauth().notice}
            onAuthenticated={handleAuthenticated}
          />
        )}
      </Match>

      <Match when={authenticatedState()}>
        {(signedIn) => (
          <Shell
            session={signedIn().session}
            route={route()}
            loggingOut={loggingOut()}
            onLogout={() => void handleLogout()}
          >
            <Show when={navBlockedNotice()}>
              {(msg) => (
                <div class="warnings-stack">
                  <div
                    class="alert alert-warn"
                    role="alert"
                    data-notice="write-in-flight"
                  >
                    <span class="badge">Action in progress</span>
                    <span class="alert-body">{msg()}</span>
                  </div>
                </div>
              )}
            </Show>

            <Show when={sessionNotice()}>
              {(msg) => (
                <div class="warnings-stack">
                  <div
                    class="alert alert-danger"
                    role="alert"
                    data-notice="acting-admin-mismatch"
                  >
                    <span class="badge">Session changed</span>
                    <span class="alert-body">{msg()}</span>
                    <button
                      type="button"
                      class="btn btn-xs"
                      onClick={() => setSessionNotice(null)}
                    >
                      Dismiss
                    </button>
                  </div>
                </div>
              )}
            </Show>

            <Show when={logoutError()}>
              {(msg) => (
                <div class="warnings-stack">
                  <div class="alert alert-danger" role="alert">
                    <span class="badge">Log out</span>
                    <span class="alert-body">{msg()}</span>
                  </div>
                </div>
              )}
            </Show>

            <Switch>
              <Match when={route().view === "overview"}>
                <OverviewView
                  actingAdmin={signedIn().session.admin}
                  unknownOutcomes={signedIn().unknownOutcomes}
                  onSessionUpdated={adoptSession}
                  onActingAdminMismatch={handleActingAdminMismatch}
                />
              </Match>
              <Match when={requestsRoute()}>
                {(r) => (
                  <RequestsView
                    state={r().state}
                    pubkey={r().pubkey}
                    beforeId={r().beforeId}
                    onLoaded={refreshSessionDeadlines}
                  />
                )}
              </Match>
              <Match when={requestDetailId()} keyed>
                {(id) => (
                  <RequestDetailView
                    id={id}
                    actingAdmin={signedIn().session.admin}
                    unknownOutcomes={signedIn().unknownOutcomes}
                    onLoaded={refreshSessionDeadlines}
                    onActingAdminMismatch={handleActingAdminMismatch}
                  />
                )}
              </Match>
              <Match when={openAttemptsRoute()}>
                {(r) => (
                  <OpenAttemptsView
                    state={r().state}
                    cursor={r().cursor}
                    onLoaded={refreshSessionDeadlines}
                  />
                )}
              </Match>
              <Match when={openAttemptDetailId()} keyed>
                {(id) => (
                  <OpenAttemptDetailView
                    id={id}
                    actingAdmin={signedIn().session.admin}
                    unknownOutcomes={signedIn().unknownOutcomes}
                    onLoaded={refreshSessionDeadlines}
                    onActingAdminMismatch={handleActingAdminMismatch}
                  />
                )}
              </Match>
              <Match when={route().view === "pending-channels"}>
                <PendingChannelsView onLoaded={refreshSessionDeadlines} />
              </Match>
              <Match when={actionsRoute()}>
                {(r) => <ActionsView beforeId={r().beforeId} onLoaded={refreshSessionDeadlines} />}
              </Match>
              <Match when={statisticsRoute()}>
                {(r) => <StatisticsView days={r().days} onLoaded={refreshSessionDeadlines} />}
              </Match>
              <Match when={boxRoute()}>
                {(r) => (
                  <BoxSection
                    route={r()}
                    actingAdmin={signedIn().session.admin}
                    unknownOutcomes={signedIn().unknownOutcomes}
                    onSessionUpdated={adoptSession}
                    onLoaded={refreshSessionDeadlines}
                    onActingAdminMismatch={handleActingAdminMismatch}
                  />
                )}
              </Match>
              <Match when={route().view === "admins"}>
                <AdminsView
                  actingAdmin={signedIn().session.admin}
                  unknownOutcomes={signedIn().unknownOutcomes}
                  onLoaded={refreshSessionDeadlines}
                  onActingAdminMismatch={handleActingAdminMismatch}
                  onSelfRemovalStart={handleSelfRemovalStart}
                  onSelfRemovalFinish={handleSelfRemovalFinish}
                />
              </Match>
              <Match when={notFoundRoute()}>
                {(nf) => (
                  <section class="panel" role="alert">
                    <h2 class="page-title">Page not found</h2>
                    <p class="muted">{nf().reason}</p>
                    <p class="panel-meta mono">Route: {nf().rawPath || "/"}</p>
                    <p>
                      <a href="#/">Return to Overview</a> ·{" "}
                      <a href="#/requests">Requests</a> ·{" "}
                      <a href="#/open-attempts">Open attempts</a>
                    </p>
                  </section>
                )}
              </Match>
            </Switch>
          </Shell>
        )}
      </Match>
    </Switch>
  );
}
