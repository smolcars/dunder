/**
 * In-memory store of pending "outcome not known" write notices for the current signed-in
 * session, keyed by page and target.
 *
 * Kept strictly in memory (never `localStorage` or `sessionStorage`) so leaving a page and
 * coming back keeps the notice and form lock until the admin explicitly presses "Load again"
 * and that reload succeeds, while signing out, a new login, or a session-change restart
 * forgets every entry.
 */

export type UnknownOutcomeTarget =
  | { readonly page: "overview" }
  | { readonly page: "request"; readonly id: number }
  | { readonly page: "open-attempt"; readonly id: string }
  | { readonly page: "admins" };

export interface PendingUnknownOutcome {
  readonly kind: "unknown";
  readonly badge: string;
  readonly subject: string;
  readonly summary: string;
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
  }
}

export class UnknownOutcomeStore {
  private readonly entries = new Map<string, PendingUnknownOutcome>();

  get(target: UnknownOutcomeTarget): PendingUnknownOutcome | null {
    return this.entries.get(unknownOutcomeKey(target)) ?? null;
  }

  set(target: UnknownOutcomeTarget, notice: PendingUnknownOutcome): void {
    this.entries.set(unknownOutcomeKey(target), notice);
  }

  clear(target: UnknownOutcomeTarget): void {
    this.entries.delete(unknownOutcomeKey(target));
  }

  clearAll(): void {
    this.entries.clear();
  }

  has(target: UnknownOutcomeTarget): boolean {
    return this.entries.has(unknownOutcomeKey(target));
  }

  size(): number {
    return this.entries.size;
  }
}
