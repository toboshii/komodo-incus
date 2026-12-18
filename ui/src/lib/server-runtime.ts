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

/**
 * Whether image delete / batch delete may be shown. Periphery refuses
 * DeleteImage on an Incus Server.
 */
export function allowImageDelete(incus: boolean): boolean {
  return !incus;
}

/**
 * Whether container attach terminals may be offered. Periphery refuses
 * attach on an Incus Server because `incus console` behaves differently.
 */
export function allowContainerAttach(incus: boolean): boolean {
  return !incus;
}

/**
 * Commands shown in the container terminal picker. Omits "attach" on
 * Incus Servers even when it was saved in local storage from a Docker Server.
 */
export function terminalCommands(
  commands: readonly string[],
  isServer: boolean,
  incus: boolean,
): string[] {
  if (isServer || allowContainerAttach(incus)) {
    return [...commands];
  }
  return commands.filter((command) => command !== "attach");
}

/**
 * Effective container terminal mode, falling back to Exec when attach
 * is not allowed (for example after switching from a Docker Server to
 * an Incus Server in the New Terminal dialog).
 */
export function effectiveContainerTerminalMode(
  mode: Types.ContainerTerminalMode,
  incus: boolean,
): Types.ContainerTerminalMode {
  return allowContainerAttach(incus)
    ? mode
    : Types.ContainerTerminalMode.Exec;
}

/**
 * The IDs of Servers running Incus rather than Docker, or `undefined`
 * while the full Server list has not been loaded yet.
 */
export function incusServerIds(
  servers:
    | readonly {
        id: string;
        info: { container_runtime?: Types.ContainerRuntime };
      }[]
    | undefined,
): Set<string> | undefined {
  if (!servers) {
    return undefined;
  }
  const ids = new Set<string>();
  for (const server of servers) {
    if (isIncusRuntime(server.info.container_runtime)) {
      ids.add(server.id);
    }
  }
  return ids;
}

/**
 * Whether any container row on a multi-server table belongs to a
 * non-Incus Server and can therefore be selected for batch actions.
 * Returns `false` until the full Server list is loaded.
 */
export function hasSelectableContainers(
  containers: readonly { server_id?: string }[],
  incusServers: ReadonlySet<string> | undefined,
): boolean {
  if (!incusServers) {
    return false;
  }
  return containers.some(
    (container) => !incusServers.has(container.server_id ?? ""),
  );
}

/**
 * Selection keys for only the selectable (non-Incus) container rows on
 * the global Containers page. Returns an empty list until the full
 * Server list is loaded.
 */
export function selectableContainerKeys(
  containers: readonly { server_id?: string; name: string }[],
  incusServers: ReadonlySet<string> | undefined,
  selectKey: (serverId: string | undefined, name: string) => string,
): string[] {
  if (!incusServers) {
    return [];
  }
  return containers
    .filter((container) => !incusServers.has(container.server_id ?? ""))
    .map(({ server_id, name }) => selectKey(server_id, name));
}
