// Run with: `npm test` (in `ui/`).

import { test } from "node:test";
import assert from "node:assert/strict";
import { MAX_LOG_FAILURE_CHARS, logFailureText } from "./log-failure.ts";

test("a refused read shows Core's message", () => {
  assert.equal(
    logFailureText({ status: 500, result: { error: "Incus is not running" } }),
    "The log could not be read: Incus is not running",
  );
});

test("an unreachable Core is said so", () => {
  assert.equal(
    logFailureText({ status: 1, result: { error: "Failed to fetch" } }),
    "The log could not be read: Core can't be reached.",
  );
});

test("an error without a message still says the read failed", () => {
  for (const error of [
    undefined,
    null,
    "x",
    {},
    { result: {} },
    { result: { error: "  " } },
    { result: { error: 5 } },
  ]) {
    assert.equal(logFailureText(error), "The log could not be read.");
  }
});

test("a long message is cut", () => {
  const text = logFailureText({
    status: 500,
    result: { error: "a".repeat(2000) },
  });
  assert.equal(
    text,
    `The log could not be read: ${"a".repeat(MAX_LOG_FAILURE_CHARS)}...`,
  );
  assert.equal(
    logFailureText({ result: { error: "b".repeat(MAX_LOG_FAILURE_CHARS) } }),
    `The log could not be read: ${"b".repeat(MAX_LOG_FAILURE_CHARS)}`,
  );
});
