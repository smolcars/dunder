import { For, Show, createEffect, createMemo, createSignal, onSettled } from "solid-js";

import { formatMsatAsSat } from "./amounts.ts";
import { type BoxUsersListResponse, getBoxUsers } from "./api.ts";
import { classifyBoxUserSearch, isBoxAliasSearch } from "./boxRules.ts";
import { CopyButton } from "./CopyButton.tsx";
import { shortenMiddle } from "./ids.ts";
import { describeLoadError, isNotFoundError } from "./loadError.ts";
import { boxUserDetailHash, boxUsersHash, isValidPubkeyHex } from "./router.ts";
import { RequestGuard } from "./stale.ts";
import { formatClockTime, formatLocalDateTime } from "./time.ts";

const BOX_USERS_PAGE_LIMIT = 50;

export interface BoxUsersViewProps {
  /** Called after a load has succeeded: the server has counted it as activity. */
  readonly onLoaded: () => void;
  readonly onNotFound?: () => void;
  readonly q: string | null;
  readonly beforeId: number | null;
}

export function BoxUsersView(props: BoxUsersViewProps) {
  const [data, setData] = createSignal<BoxUsersListResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  const [loadedAt, setLoadedAt] = createSignal<string | null>(null);
  const [reloadTick, setReloadTick] = createSignal(0);

  const [searchDraft, setSearchDraft] = createSignal(() => props.q ?? "");
  const [searchError, setSearchError] = createSignal<string | null>(null);

  const guard = new RequestGuard();
  let lastLoadedKey: string | null = null;

  onSettled(() => () => guard.dispose());

  const runLoad = async (
    key: string,
    q: string | null,
    beforeId: number | null,
  ): Promise<void> => {
    const { stamp, signal } = guard.begin(key);
    if (key !== lastLoadedKey) {
      setData(null);
      setLoadedAt(null);
    }
    setError(null);
    setLoading(true);

    try {
      const effectiveBeforeId = isBoxAliasSearch(q) ? null : beforeId;
      const resp = await getBoxUsers(
        { q, beforeId: effectiveBeforeId, limit: BOX_USERS_PAGE_LIMIT },
        signal,
      );
      if (!guard.isCurrent(stamp)) {
        return;
      }
      lastLoadedKey = key;
      props.onLoaded();
      setData(resp);
      setError(null);
      setLoadedAt(formatClockTime(new Date()));
      setLoading(false);
    } catch (err) {
      if (!guard.isCurrent(stamp)) {
        return;
      }
      if (isNotFoundError(err)) {
        props.onNotFound?.();
      }
      const message = describeLoadError(err, "Failed to load Lightning Box users from Dunder.");
      if (message !== null) {
        lastLoadedKey = null;
        setData(null);
        setLoadedAt(null);
        setError(message);
      }
      setLoading(false);
    }
  };

  createEffect(
    () => ({
      q: props.q,
      beforeId: props.beforeId,
      tick: reloadTick(),
    }),
    (params) => {
      const key = `box-users:${params.q ?? ""}|${params.beforeId ?? ""}`;
      void runLoad(key, params.q, params.beforeId);
    },
  );

  const navigate = (nextHash: string): void => {
    if (window.location.hash === nextHash) {
      setReloadTick((n) => n + 1);
    } else {
      window.location.hash = nextHash;
    }
  };

  const handleSearchSubmit = (ev: Event): void => {
    ev.preventDefault();
    const classified = classifyBoxUserSearch(searchDraft());
    if (!classified.ok) {
      setSearchError(classified.error);
      return;
    }
    setSearchError(null);
    navigate(boxUsersHash({ q: classified.query, beforeId: null }));
  };

  const handleClear = (): void => {
    setSearchDraft("");
    setSearchError(null);
    navigate(boxUsersHash({}));
  };

  const isAliasSearch = createMemo(() => isBoxAliasSearch(props.q));

  const activeSearchLabel = createMemo(() => {
    const q = props.q;
    if (q === null) {
      return null;
    }
    return isValidPubkeyHex(q)
      ? `Filtering by exact public key ${shortenMiddle(q)}.`
      : `Filtering by alias prefix "${q}" (alphabetical order).`;
  });

  return (
    <div>
      <div class="toolbar">
        <div>
          <h2 class="page-title">Users</h2>
          <Show when={loadedAt()}>
            {(time) => <span class="panel-meta">As of {time()}</span>}
          </Show>
        </div>
        <div class="refresh-controls">
          <button
            type="button"
            class="btn btn-sm"
            disabled={loading()}
            onClick={() => setReloadTick((n) => n + 1)}
          >
            {loading() ? "Loading…" : "Refresh"}
          </button>
        </div>
      </div>

      <section class="panel filter-panel" aria-label="Search Lightning Box users">
        <form class="filter-bar" onSubmit={handleSearchSubmit}>
          <label class="filter-field filter-field-grow">
            <span class="filter-label">Search by alias prefix or public key</span>
            <input
              type="text"
              class="input mono"
              placeholder="Alias prefix (1–16 a–z, 0–9) or 66-character lower-case hex public key"
              value={searchDraft()}
              onInput={(e) => {
                setSearchDraft(e.currentTarget.value);
                setSearchError(null);
              }}
            />
          </label>

          <div class="filter-actions">
            <button type="submit" class="btn btn-primary btn-sm">
              Search
            </button>
            <Show when={props.q !== null || props.beforeId !== null}>
              <button type="button" class="btn btn-sm" onClick={handleClear}>
                Clear
              </button>
            </Show>
          </div>
        </form>

        <Show when={searchError()}>
          {(msg) => (
            <p class="field-error" role="alert">
              {msg()}
            </p>
          )}
        </Show>

        <Show when={activeSearchLabel()}>
          {(label) => <p class="panel-meta filter-note">{label()}</p>}
        </Show>

        <Show when={props.beforeId !== null && !isAliasSearch()}>
          <p class="panel-meta filter-note">
            Showing older page (user id &lt; {props.beforeId}).{" "}
            <a href={boxUsersHash({ q: props.q })}>Back to newest</a>
          </p>
        </Show>
      </section>

      <Show when={error()}>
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
                onClick={() => setReloadTick((n) => n + 1)}
              >
                Try again
              </button>
            </div>
          </section>
        )}
      </Show>

      <Show when={error() === null}>
        <section class="panel">
          <Show when={data()} fallback={<p class="muted">Loading users…</p>}>
            {(page) => (
              <div>
                <Show
                  when={page().users.length > 0}
                  fallback={<p class="muted">No users match the current filter.</p>}
                >
                  <div class="table-wrap">
                    <table class="data-table data-table-dense">
                      <thead>
                        <tr>
                          <th>Alias</th>
                          <th>Public key</th>
                          <th>Blocked</th>
                          <th>Connected</th>
                          <th class="num">Balance</th>
                          <th>Created</th>
                        </tr>
                      </thead>
                      <tbody>
                        <For each={page().users}>
                          {(user) => (
                            <tr class={{ "row-warn": user.blocked }}>
                              <td class="nowrap">
                                <a class="mono strong-link" href={boxUserDetailHash(user.id)}>
                                  {user.alias}
                                </a>
                              </td>
                              <td>
                                <div class="id-cell">
                                  <span class="mono" title={user.pubkey}>
                                    {shortenMiddle(user.pubkey)}
                                  </span>
                                  <CopyButton
                                    value={user.pubkey}
                                    label={`Copy public key for ${user.alias}`}
                                  />
                                </div>
                              </td>
                              <td class="nowrap">
                                <span
                                  class={[
                                    "status-pill",
                                    user.blocked ? "status-danger" : "status-neutral",
                                  ]}
                                >
                                  {user.blocked ? "Blocked" : "No"}
                                </span>
                              </td>
                              <td class="nowrap">
                                <span
                                  class={[
                                    "status-pill",
                                    user.connected ? "status-ok" : "status-neutral",
                                  ]}
                                >
                                  {user.connected ? "Connected" : "Offline"}
                                </span>
                              </td>
                              <td class="num">{formatMsatAsSat(user.balanceMsat)}</td>
                              <td class="ts-cell">{formatLocalDateTime(user.createdAt)}</td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>

                <Show
                  when={!isAliasSearch()}
                  fallback={
                    <Show when={page().users.length === BOX_USERS_PAGE_LIMIT}>
                      <p class="panel-meta filter-note">
                        These are the first {BOX_USERS_PAGE_LIMIT} matches in alphabetical order;
                        type more of the alias to narrow the search.
                      </p>
                    </Show>
                  }
                >
                  <div class="pager">
                    <Show when={props.beforeId !== null}>
                      <a class="btn btn-sm" href={boxUsersHash({ q: props.q })}>
                        Newest
                      </a>
                    </Show>
                    <Show when={page().nextBeforeId}>
                      {(nextId) => (
                        <a
                          class="btn btn-sm"
                          href={boxUsersHash({ q: props.q, beforeId: nextId() })}
                        >
                          Older
                        </a>
                      )}
                    </Show>
                  </div>
                </Show>
              </div>
            )}
          </Show>
        </section>
      </Show>
    </div>
  );
}
