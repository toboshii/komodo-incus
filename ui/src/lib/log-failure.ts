/** Longest Core error shown in place of a log. */
export const MAX_LOG_FAILURE_CHARS = 500;

/**
 * What a log section shows when Core refused or failed the log read,
 * in place of "No log." (which would say the log is empty). `error` is
 * what the read rejected with: a `RequestError` from komodo_client
 * (`status` 1 when Core can't be reached, else Core's `result.error`).
 */
export function logFailureText(error: unknown): string {
  const { status, result } = (error ?? {}) as {
    status?: unknown;
    result?: { error?: unknown };
  };
  if (status === 1) return "The log could not be read: Core can't be reached.";
  const message = result?.error;
  if (typeof message === "string" && message.trim()) {
    const text = message.trim();
    return `The log could not be read: ${
      text.length > MAX_LOG_FAILURE_CHARS
        ? text.slice(0, MAX_LOG_FAILURE_CHARS) + "..."
        : text
    }`;
  }
  return "The log could not be read.";
}
