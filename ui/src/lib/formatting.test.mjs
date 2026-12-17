// Run with: `npm test` (in `ui/`).

import { test } from "node:test";
import assert from "node:assert/strict";
import { Types } from "komodo_client";
import { fmtContainerState } from "./formatting.ts";

test("unknown container state formats as unknown, never blank", () => {
  assert.equal(
    fmtContainerState(Types.ContainerStateStatusEnum.Empty),
    "unknown",
  );
  assert.equal(
    fmtContainerState(
      Types.ContainerStateStatusEnum.Running,
      Types.HealthStatusEnum.Healthy,
    ),
    "running",
  );
  assert.equal(
    fmtContainerState(
      Types.ContainerStateStatusEnum.Running,
      Types.HealthStatusEnum.Unhealthy,
    ),
    "running (unhealthy)",
  );
  assert.equal(
    fmtContainerState(
      Types.ContainerStateStatusEnum.Exited,
      Types.HealthStatusEnum.Unhealthy,
    ),
    "exited",
  );
  assert.equal(fmtContainerState(undefined), undefined);
});
