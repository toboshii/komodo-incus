import { Types } from "komodo_client";

export type ServerDockerView = "Containers" | "Networks" | "Volumes" | "Images";

/** Whether a Server's container runtime is Incus rather than Docker. */
export function isIncusRuntime(
  runtime: Types.ContainerRuntime | undefined,
): boolean {
  return runtime === Types.ContainerRuntime.Incus;
}

/**
 * The Server container-resource tabs available for the runtime.
 * Incus does not read networks or volumes yet, so those tabs are hidden
 * instead of showing empty tables.
 */
export function serverDockerViews(incus: boolean): ServerDockerView[] {
  return incus
    ? ["Containers", "Images"]
    : ["Containers", "Networks", "Volumes", "Images"];
}

/**
 * The active Server container-resource tab, falling back to Containers
 * when a remembered Docker-only tab is not available on an Incus Server.
 */
export function activeServerDockerView(
  view: ServerDockerView,
  incus: boolean,
): ServerDockerView {
  const views = serverDockerViews(incus);
  return views.includes(view) ? view : "Containers";
}

/**
 * Whether batch container actions (Start, Restart, Pause, Unpause, Stop,
 * Destroy) may be shown. Periphery refuses container actions on Incus.
 */
export function allowContainerBatchActions(
  selectable: boolean | undefined,
  incus: boolean,
): boolean {
  return Boolean(selectable && !incus);
}
