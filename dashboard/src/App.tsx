import { Match, Show, Switch, createMemo, createSignal, onSettled } from "solid-js";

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
import { OverviewView } from "./OverviewView.tsx";
import { type DashboardRoute, parseHashRoute } from "./router.ts";
import { Shell } from "./Shell.tsx";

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

  const checkSession = async (): Promise<void> => {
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
            <Show
              when={route().view === "overview"}
              fallback={
                <section class="panel">
                  <h2 class="page-title">Page not available</h2>
                  <p class="muted">
                    That section is not available in this build.{" "}
                    <a href="#/">Return to Overview</a>.
                  </p>
                </section>
              }
            >
              <OverviewView onSessionUpdated={handleSessionUpdated} />
            </Show>
          </Shell>
        )}
      </Match>
    </Switch>
  );
}
