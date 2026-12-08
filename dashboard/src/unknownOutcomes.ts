/**
 * In-memory store of pending "outcome not known" write notices for one signed-in view,
 * keyed by page and target.
 *
 * Kept strictly in memory (never `localStorage` or `sessionStorage`) so leaving a page and
 * coming back keeps the notice and form lock until the admin explicitly presses "Load again"
 * and that reload succeeds. When the session on screen ends or is replaced, the store is
 * permanently retired and a fresh store is created for the next signed-in view; a late write
 * handler from the previous view tree holds a reference to the retired store, which ignores
 * `set` and `clear` and cannot pollute the new session's store.
 */

export type UnknownOutcomeTarget =
  | { readonly page: "overview" }
  | { readonly page: "request"; readonly id: number }
  | { readonly page: "open-attempt"; readonly id: string }
  | { readonly page: "admins" }
  | { readonly page: "box-overview" }
  | { readonly page: "box-user"; readonly id: number }
  | { readonly page: "box-payments" }
  | { readonly page: "box-withdrawals" };

export interface PendingUnknownOutcome {
  readonly kind: "unknown";
  readonly badge: string;
  readonly subject: string;
  readonly summary: string;
  /** For list views (Lightning Box payments and withdrawals), the row id whose write outcome is unknown. */
  readonly rowId?: number;
  /** Optional detail shown beneath `summary` (e.g. if a targeted reload could not find the row). */
  readonly detail?: string | null;
}

export function unknownOutcomeKey(target: UnknownOutcomeTarget): string {
  switch (target.page) {
    case "overview":
      return "overview";
    case "request":
      return `request:${target.id}`;
    case "open-attempt":
      return `open-attempt:${target.id}`;
    case "admins":
      return "admins";
    case "box-overview":
      return "box-overview";
    case "box-user":
      return `box-user:${target.id}`;
    case "box-payments":
      return "box-payments";
    case "box-withdrawals":
      return "box-withdrawals";
  }
}

export class UnknownOutcomeStore {
  private readonly entries = new Map<string, PendingUnknownOutcome>();
  private retired = false;

  isRetired(): boolean {
    return this.retired;
  }

  /**
   * Permanently retires this store, clearing its entries and returning how many were
   * dropped. Subsequent `set`/`clear` calls are ignored and reads return `null`/`false`/`0`.
   */
  retire(): number {
    if (this.retired) {
      return 0;
    }
    const dropped = this.entries.size;
    this.entries.clear();
    this.retired = true;
    return dropped;
  }

  get(target: UnknownOutcomeTarget): PendingUnknownOutcome | null {
    if (this.retired) {
      return null;
    }
    return this.entries.get(unknownOutcomeKey(target)) ?? null;
  }

  set(target: UnknownOutcomeTarget, notice: PendingUnknownOutcome): void {
    if (this.retired) {
      return;
    }
    this.entries.set(unknownOutcomeKey(target), notice);
  }

  clear(target: UnknownOutcomeTarget): void {
    if (this.retired) {
      return;
    }
    this.entries.delete(unknownOutcomeKey(target));
  }

  has(target: UnknownOutcomeTarget): boolean {
    if (this.retired) {
      return false;
    }
    return this.entries.has(unknownOutcomeKey(target));
  }

  size(): number {
    return this.retired ? 0 : this.entries.size;
  }
}
