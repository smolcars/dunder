import { Match, Show, Switch, createMemo, createSignal, onSettled } from "solid-js";

import { ActionsView } from "./ActionsView.tsx";
import {
  ApiError,
  type LoginCompleteAuthenticatedResponse,
  type SessionResponse,
  classifyApiError,
  getSession,
  logout,
  setUnauthorizedHandler,
} from "./api.ts";
import { LoginView } from "./LoginView.tsx";
import { OpenAttemptDetailView } from "./OpenAttemptDetailView.tsx";
import { OpenAttemptsView } from "./OpenAttemptsView.tsx";
import { OverviewView } from "./OverviewView.tsx";
import { PendingChannelsView } from "./PendingChannelsView.tsx";
import { RequestDetailView } from "./RequestDetailView.tsx";
import { RequestsView } from "./RequestsView.tsx";
import { type DashboardRoute, parseHashRoute } from "./router.ts";
import { Shell } from "./Shell.tsx";
import { StatisticsView } from "./StatisticsView.tsx";

type AuthState =
  | { readonly kind: "checking" }
  | { readonly kind: "unauthenticated"; readonly notice: string | null }
  | { readonly kind: "config_error"; readonly title: string; readonly message: string }
  | { readonly kind: "authenticated"; readonly session: SessionResponse };

export function App() {
  const [auth, setAuth] = createSignal<AuthState>({ kind: "checking" });
  const [route, setRoute] = createSignal<DashboardRoute>(
    parseHashRoute(window.location.hash),
  );
  const [loggingOut, setLoggingOut] = createSignal(false);
  const [logoutError, setLogoutError] = createSignal<string | null>(null);

  // Counts the sessions this page has shown, so an answer about an earlier one is dropped.
  let sessionEpoch = 0;
  let deadlinesRequest: AbortController | null = null;

  const checkSession = async (): Promise<void> => {
    sessionEpoch += 1;
    setLogoutError(null);
    setAuth({ kind: "checking" });
    try {
      const session = await getSession(undefined, false);
      setAuth({ kind: "authenticated", session });
    } catch (err) {
      if (err instanceof ApiError) {
        const action = classifyApiError(err);
        if (action.kind === "unauthorized") {
          setAuth({ kind: "unauthenticated", notice: null });
          return;
        }
        if (action.kind === "config_error") {
          setAuth({
            kind: "config_error",
            title: action.title,
            message: action.message,
          });
          return;
        }
        setAuth({ kind: "unauthenticated", notice: action.message });
        return;
      }
      setAuth({
        kind: "unauthenticated",
        notice: "Could not verify session with Dunder.",
      });
    }
  };

  onSettled(() => {
    setUnauthorizedHandler(() => {
      sessionEpoch += 1;
      setLogoutError(null);
      setAuth({
        kind: "unauthenticated",
        notice: "Your session expired or was revoked. Log in again.",
      });
    });

    const onHashChange = (): void => {
      setRoute(parseHashRoute(window.location.hash));
    };
    window.addEventListener("hashchange", onHashChange);

    void checkSession();

    return () => {
      setUnauthorizedHandler(null);
      window.removeEventListener("hashchange", onHashChange);
    };
  });

  const handleAuthenticated = (resp: LoginCompleteAuthenticatedResponse): void => {
    sessionEpoch += 1;
    setLogoutError(null);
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
    });
  };

  const handleSessionUpdated = (session: SessionResponse): void => {
    setAuth({ kind: "authenticated", session });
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
    const epoch = sessionEpoch;
    getSession(controller.signal).then(
      (session) => {
        if (epoch === sessionEpoch && !controller.signal.aborted) {
          setAuth({ kind: "authenticated", session });
        }
      },
      () => {
        // Dunder's own "no session" answer is handled by the unauthorized handler. After
        // any other failure the countdown stays as it was; the next load asks again.
      },
    );
  };

  // "Logged out." is shown only when Dunder itself says so: its success answer, or its own
  // `UNAUTHORIZED` answer (there is no session). After anything else (a rate limit, a
  // network error, an answer from a proxy) it is not known whether the request reached
  // Dunder, so the page claims neither: it stays as it is and says the log out is not
  // confirmed. If the session did end, the next request shows the login view.
  const handleLogout = async (): Promise<void> => {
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
    if (ended) {
      sessionEpoch += 1;
      setAuth({ kind: "unauthenticated", notice: "Logged out." });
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

  const authSession = createMemo(() => {
    const a = auth();
    return a.kind === "authenticated" ? a.session : null;
  });

  const requestsRoute = createMemo(() => {
    const r = route();
    return r.view === "requests" ? r : null;
  });

  const requestDetailRoute = createMemo(() => {
    const r = route();
    return r.view === "request-detail" ? r : null;
  });

  const openAttemptsRoute = createMemo(() => {
    const r = route();
    return r.view === "open-attempts" ? r : null;
  });

  const openAttemptDetailRoute = createMemo(() => {
    const r = route();
    return r.view === "open-attempt-detail" ? r : null;
  });

  const actionsRoute = createMemo(() => {
    const r = route();
    return r.view === "actions" ? r : null;
  });

  const statisticsRoute = createMemo(() => {
    const r = route();
    return r.view === "statistics" ? r : null;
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

      <Match when={authSession()}>
        {(session) => (
          <Shell
            session={session()}
            route={route()}
            loggingOut={loggingOut()}
            onLogout={() => void handleLogout()}
          >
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
                <OverviewView onSessionUpdated={handleSessionUpdated} />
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
              <Match when={requestDetailRoute()}>
                {(r) => <RequestDetailView id={r().id} onLoaded={refreshSessionDeadlines} />}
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
              <Match when={openAttemptDetailRoute()}>
                {(r) => <OpenAttemptDetailView id={r().id} onLoaded={refreshSessionDeadlines} />}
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
