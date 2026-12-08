import { ApiError, classifyApiError } from "./api.ts";

/**
 * Turns a failed API request into an operator-facing message, or `null` when the failure
 * should be ignored silently (the request was aborted, or Dunder returned `401 UNAUTHORIZED`
 * and the global unauthorized handler is taking the user back to the login view).
 */
export function describeLoadError(reason: unknown, fallback: string): string | null {
  if (reason instanceof DOMException && reason.name === "AbortError") {
    return null;
  }
  if (reason instanceof ApiError) {
    const action = classifyApiError(reason);
    if (action.kind === "unauthorized") {
      return null;
    }
    return action.message;
  }
  return fallback;
}

export function isNotFoundError(reason: unknown): boolean {
  return reason instanceof ApiError && reason.httpStatus === 404 && reason.code === "NOT_FOUND";
}
