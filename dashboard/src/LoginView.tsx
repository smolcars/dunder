import { Show, createSignal, onSettled } from "solid-js";

import { formatDurationSecs } from "./amounts.ts";
import {
  ApiError,
  type LoginCompleteAuthenticatedResponse,
  classifyApiError,
  completeLogin,
  startLogin,
} from "./api.ts";
import { QrCode } from "./QrCode.tsx";

const LOGIN_POLL_INTERVAL_MS = 2_000;

export interface LoginViewProps {
  readonly notice: string | null;
  readonly onAuthenticated: (auth: LoginCompleteAuthenticatedResponse) => void;
}

interface ActiveChallenge {
  readonly lnurl: string;
  readonly k1: string;
  readonly token: string;
  readonly expiresAtMs: number;
}

export function LoginView(props: LoginViewProps) {
  const [challenge, setChallenge] = createSignal<ActiveChallenge | null>(null);
  const [secondsLeft, setSecondsLeft] = createSignal(0);
  const [loading, setLoading] = createSignal(true);
  const [expired, setExpired] = createSignal(false);
  const [errorTitle, setErrorTitle] = createSignal<string | null>(null);
  const [errorMessage, setErrorMessage] = createSignal<string | null>(null);
  const [copyStatus, setCopyStatus] = createSignal<string | null>(null);

  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let countdownTimer: ReturnType<typeof setInterval> | null = null;
  let copyTimer: ReturnType<typeof setTimeout> | null = null;
  let activeAbort: AbortController | null = null;
  let disposed = false;

  const stopChallenge = (): void => {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
    if (countdownTimer !== null) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    }
    if (activeAbort !== null) {
      activeAbort.abort();
      activeAbort = null;
    }
  };

  const schedulePoll = (active: ActiveChallenge, delayMs: number): void => {
    if (disposed) {
      return;
    }
    pollTimer = setTimeout(() => {
      void pollOnce(active);
    }, delayMs);
  };

  const pollOnce = async (active: ActiveChallenge): Promise<void> => {
    if (disposed) {
      return;
    }
    if (Date.now() >= active.expiresAtMs) {
      stopChallenge();
      setSecondsLeft(0);
      setExpired(true);
      return;
    }

    const controller = new AbortController();
    activeAbort = controller;

    try {
      const resp = await completeLogin(active.token, active.k1, controller.signal);
      if (disposed) {
        return;
      }
      if (resp.state === "authenticated") {
        stopChallenge();
        setChallenge(null);
        props.onAuthenticated(resp);
        return;
      }
      schedulePoll(active, LOGIN_POLL_INTERVAL_MS);
    } catch (err) {
      if (disposed || (err instanceof DOMException && err.name === "AbortError")) {
        return;
      }
      if (err instanceof ApiError) {
        const action = classifyApiError(err);
        // Any 401 ends this challenge: it expired, Dunder restarted, the admin was removed
        // after the wallet approved (the challenge is used up then), or something in front
        // of Dunder refuses the request. Polling on would only repeat the refusal.
        if (err.httpStatus === 401) {
          stopChallenge();
          setExpired(true);
          setErrorTitle(null);
          if (action.kind === "invalid_login_token") {
            setErrorMessage(action.message);
          } else if (action.kind === "unauthorized") {
            setErrorMessage("Dunder refused this login. Start a new login.");
          } else {
            setErrorMessage(`${action.message} Start a new login.`);
          }
          return;
        }
        if (action.kind === "config_error") {
          stopChallenge();
          setErrorTitle(action.title);
          setErrorMessage(action.message);
          return;
        }
        if (action.kind === "rate_limited") {
          setErrorTitle("Rate limited");
          setErrorMessage(action.message);
          const waitMs = Math.max(
            LOGIN_POLL_INTERVAL_MS,
            (action.retryAfterSecs ?? 5) * 1000,
          );
          schedulePoll(active, waitMs);
          return;
        }
        setErrorTitle(null);
        setErrorMessage(action.message);
      } else {
        setErrorTitle(null);
        setErrorMessage("Unexpected error while waiting for login approval.");
      }
      schedulePoll(active, LOGIN_POLL_INTERVAL_MS);
    }
  };

  const beginLogin = async (): Promise<void> => {
    stopChallenge();
    setLoading(true);
    setExpired(false);
    setErrorTitle(null);
    setErrorMessage(null);
    setCopyStatus(null);
    setChallenge(null);

    const controller = new AbortController();
    activeAbort = controller;

    try {
      const resp = await startLogin(controller.signal);
      if (disposed) {
        return;
      }
      const expiresAtMs = Date.now() + resp.expiresInSecs * 1000;
      const active: ActiveChallenge = {
        lnurl: resp.lnurl,
        k1: resp.k1,
        token: resp.token,
        expiresAtMs,
      };
      setChallenge(active);
      setSecondsLeft(resp.expiresInSecs);
      setLoading(false);

      countdownTimer = setInterval(() => {
        const remaining = Math.max(0, Math.ceil((active.expiresAtMs - Date.now()) / 1000));
        setSecondsLeft(remaining);
        if (remaining <= 0) {
          stopChallenge();
          setExpired(true);
        }
      }, 1000);

      schedulePoll(active, LOGIN_POLL_INTERVAL_MS);
    } catch (err) {
      if (disposed || (err instanceof DOMException && err.name === "AbortError")) {
        return;
      }
      setLoading(false);
      if (err instanceof ApiError) {
        const action = classifyApiError(err);
        if (action.kind === "config_error") {
          setErrorTitle(action.title);
          setErrorMessage(action.message);
        } else {
          setErrorTitle(action.kind === "rate_limited" ? "Rate limited" : null);
          setErrorMessage(action.message);
        }
      } else {
        setErrorTitle(null);
        setErrorMessage("Failed to start login challenge.");
      }
    }
  };

  const handleCopyLnurl = async (): Promise<void> => {
    const active = challenge();
    if (active === null) {
      return;
    }
    if (copyTimer !== null) {
      clearTimeout(copyTimer);
      copyTimer = null;
    }
    try {
      await navigator.clipboard.writeText(active.lnurl);
      setCopyStatus("Copied");
    } catch {
      setCopyStatus("Copy failed — select text above");
    }
    copyTimer = setTimeout(() => {
      setCopyStatus(null);
    }, 3000);
  };

  onSettled(() => {
    void beginLogin();
    return () => {
      disposed = true;
      stopChallenge();
      if (copyTimer !== null) {
        clearTimeout(copyTimer);
        copyTimer = null;
      }
    };
  });

  return (
    <div class="login-wrap">
      <main class="login-card">
        <h1 class="login-title">Dunder Admin</h1>
        <p class="login-subtitle">Sign in with LNURL-auth using an admin Lightning wallet.</p>

        <Show when={props.notice}>
          {(notice) => (
            <div class="alert alert-warn warnings-stack" role="status">
              <span class="badge">Session</span>
              <span class="alert-body">{notice()}</span>
            </div>
          )}
        </Show>

        <Show when={errorMessage()}>
          {(msg) => (
            <div class="alert alert-danger warnings-stack" role="alert">
              <span class="badge">Error</span>
              <div class="alert-body">
                <Show when={errorTitle()}>
                  {(title) => <div class="alert-title">{title()}</div>}
                </Show>
                <div>{msg()}</div>
              </div>
            </div>
          )}
        </Show>

        <Show when={loading()}>
          <p class="muted">Starting login challenge…</p>
        </Show>

        <Show when={challenge()}>
          {(active) => (
            <div>
              <QrCode
                value={active().lnurl}
                label="LNURL-auth login QR code"
              />

              <div class="login-meta">
                <span>
                  <Show
                    when={!expired()}
                    fallback={<strong>Challenge expired</strong>}
                  >
                    Waiting for wallet approval…
                  </Show>
                </span>
                <span>
                  <Show when={!expired()}>
                    Expires in {formatDurationSecs(secondsLeft())}
                  </Show>
                </span>
              </div>

              <div class="lnurl-box mono">{active().lnurl}</div>

              <div class="login-actions">
                <button
                  type="button"
                  class="btn btn-primary"
                  onClick={() => void handleCopyLnurl()}
                >
                  Copy LNURL
                </button>
                <a class="btn" href={`lightning:${active().lnurl}`}>
                  Open in wallet
                </a>
                <button
                  type="button"
                  class="btn"
                  onClick={() => void beginLogin()}
                >
                  Start again
                </button>
              </div>

              <Show when={copyStatus()}>
                {(status) => <p class="muted" role="status">{status()}</p>}
              </Show>
            </div>
          )}
        </Show>

        <Show when={!loading() && challenge() === null}>
          <div class="login-actions">
            <button
              type="button"
              class="btn btn-primary"
              onClick={() => void beginLogin()}
            >
              Start again
            </button>
          </div>
        </Show>

        <p class="login-note">
          Scan this code only on a page you opened yourself. If your wallet&apos;s key is not
          configured as an admin, the wallet shows the rejection reason directly (and Dunder logs
          the key so you can add it with <span class="mono">dunder admin add</span>).
        </p>
      </main>
    </div>
  );
}
