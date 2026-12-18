import { Types } from "komodo_client";
import type { UsableResource } from "@/resources";
import { fmtTimeOfDay } from "./timezone.ts";

export const fmtVersion = (version: Types.Version | undefined) => {
  if (!version) return "...";
  const { major, minor, patch } = version;
  if (major === 0 && minor === 0 && patch === 0) return "Latest";
  return `v${major}.${minor}.${patch}`;
};

export function fmtResourceType(type: UsableResource) {
  if (type === "ResourceSync") {
    return "Resource Sync";
  }
  return type;
}

/**
 * The container state for display, including the healthcheck
 * status when it is `unhealthy`, e.g. `running (unhealthy)`.
 */
export function fmtContainerState(
  state: Types.ContainerStateStatusEnum | undefined,
  health?: Types.HealthStatusEnum,
): string | undefined {
  if (
    state === Types.ContainerStateStatusEnum.Running &&
    health === Types.HealthStatusEnum.Unhealthy
  ) {
    return `${state} (unhealthy)`;
  }
  // Told, but not a state known here: not shown as blank.
  if (state === Types.ContainerStateStatusEnum.Empty) {
    return "unknown";
  }
  return state;
}

export function fmtPortMount(port: Types.Port) {
  return `${port.IP ? port.IP + ":" : ""}${port.PublicPort ?? "NONE"}:${port.PrivatePort ?? "NONE"}${port.Type ? "/" + port.Type : ""}`;
}

export function fmtMaintenanceWindowTime(window: Types.MaintenanceWindow) {
  const time = fmtTimeOfDay(window.hour ?? 0, window.minute ?? 0);
  return `${time} ${window.timezone ? `(${window.timezone})` : ""}`;
}
