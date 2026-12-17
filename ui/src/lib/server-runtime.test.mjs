// Run with: `npm test` (in `ui/`).

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Types } from "komodo_client";
import {
  activeServerDockerView,
  allowContainerBatchActions,
  isIncusRuntime,
  serverDockerViews,
} from "./server-runtime.ts";

test("isIncusRuntime matches only Incus", () => {
  assert.equal(isIncusRuntime(Types.ContainerRuntime.Incus), true);
  assert.equal(isIncusRuntime(Types.ContainerRuntime.Docker), false);
  assert.equal(isIncusRuntime(undefined), false);
});

test("useIsIncusServer delegates directly to isIncusRuntime", () => {
  const source = readFileSync(
    new URL("../resources/server/runtime.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    source,
    /export function useIsIncusServer[\s\S]*?return isIncusRuntime\(useServer\(id\)\?\.info\.container_runtime\);/,
  );
});

test("Networks and Volumes tabs are hidden on an Incus Server", () => {
  assert.deepEqual(serverDockerViews(true), ["Containers", "Images"]);
  assert.deepEqual(serverDockerViews(false), [
    "Containers",
    "Networks",
    "Volumes",
    "Images",
  ]);
  assert.equal(activeServerDockerView("Networks", true), "Containers");
  assert.equal(activeServerDockerView("Volumes", true), "Containers");
  assert.equal(activeServerDockerView("Images", true), "Images");
  assert.equal(activeServerDockerView("Networks", false), "Networks");
  assert.equal(activeServerDockerView("Volumes", false), "Volumes");
});

test("batch container actions are hidden on an Incus Server", () => {
  assert.equal(allowContainerBatchActions(true, true), false);
  assert.equal(allowContainerBatchActions(false, true), false);
  assert.equal(allowContainerBatchActions(true, false), true);
  assert.equal(allowContainerBatchActions(false, false), false);
  assert.equal(allowContainerBatchActions(undefined, false), false);
});
