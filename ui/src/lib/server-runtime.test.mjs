// Run with: `npm test` (in `ui/`).

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Types } from "komodo_client";
import {
  activeServerDockerView,
  allowContainerAttach,
  allowContainerBatchActions,
  allowImageDelete,
  effectiveContainerTerminalMode,
  hasSelectableContainers,
  incusServerIds,
  isIncusRuntime,
  selectableContainerKeys,
  serverDockerViews,
  terminalCommands,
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

test("image delete is hidden on an Incus Server", () => {
  assert.equal(allowImageDelete(true), false);
  assert.equal(allowImageDelete(false), true);
});

test("container attach is hidden on an Incus Server", () => {
  assert.equal(allowContainerAttach(true), false);
  assert.equal(allowContainerAttach(false), true);

  assert.deepEqual(terminalCommands(["sh", "bash", "attach"], false, true), [
    "sh",
    "bash",
  ]);
  assert.deepEqual(terminalCommands(["sh", "bash", "attach"], false, false), [
    "sh",
    "bash",
    "attach",
  ]);
  assert.deepEqual(terminalCommands(["sh", "bash", "attach"], true, true), [
    "sh",
    "bash",
    "attach",
  ]);

  assert.equal(
    effectiveContainerTerminalMode(Types.ContainerTerminalMode.Attach, true),
    Types.ContainerTerminalMode.Exec,
  );
  assert.equal(
    effectiveContainerTerminalMode(Types.ContainerTerminalMode.Exec, true),
    Types.ContainerTerminalMode.Exec,
  );
  assert.equal(
    effectiveContainerTerminalMode(Types.ContainerTerminalMode.Attach, false),
    Types.ContainerTerminalMode.Attach,
  );
});

test("global Containers page excludes Incus rows from selection and batch actions", () => {
  const incusServers = incusServerIds([
    { id: "s-docker", info: { container_runtime: Types.ContainerRuntime.Docker } },
    { id: "s-incus", info: { container_runtime: Types.ContainerRuntime.Incus } },
    { id: "s-unknown", info: {} },
  ]);
  assert.deepEqual([...incusServers], ["s-incus"]);
  assert.equal(incusServerIds(undefined), undefined);

  const onlyIncus = [{ server_id: "s-incus", name: "app-web-1" }];
  assert.equal(hasSelectableContainers(onlyIncus, incusServers), false);
  assert.deepEqual(
    selectableContainerKeys(onlyIncus, incusServers, (s, n) => `${s} ${n}`),
    [],
  );

  const mixed = [
    { server_id: "s-incus", name: "app-web-1" },
    { server_id: "s-docker", name: "nginx" },
  ];
  // Until the full Server list is loaded, no rows are selectable.
  assert.equal(hasSelectableContainers(mixed, undefined), false);
  assert.deepEqual(
    selectableContainerKeys(mixed, undefined, (s, n) => `${s} ${n}`),
    [],
  );

  assert.equal(hasSelectableContainers(mixed, incusServers), true);
  assert.deepEqual(
    selectableContainerKeys(mixed, incusServers, (s, n) => `${s} ${n}`),
    ["s-docker nginx"],
  );
});

test("UI components wire Incus runtime guards", () => {
  // Server docker tabs hide Networks/Volumes and fall back from stored tab.
  const serverDocker = readFileSync(
    new URL("../resources/server/docker/index.tsx", import.meta.url),
    "utf8",
  );
  assert.match(serverDocker, /const incus = useIsIncusServer\(id\);/);
  assert.match(
    serverDocker,
    /const view = activeServerDockerView\(storedView, incus\);/,
  );
  assert.match(
    serverDocker,
    /return serverDockerViews\(incus\)\.map\(\(v\) => allTabs\[v\]\);/,
  );

  // ContainersSection hides batch actions and row selection on Incus.
  const containersSection = readFileSync(
    new URL("../components/docker/containers-section.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    containersSection,
    /const incus = useIsIncusServer\(serverId\);/,
  );
  assert.match(
    containersSection,
    /const canSelect = allowContainerBatchActions\(selectable, incus\);/,
  );
  assert.match(
    containersSection,
    /\{canSelect && <DockerBatchExecutions type="Container" \/>\}/,
  );
  assert.match(containersSection, /selectOptions=\{\s*canSelect\s*\?/);

  // Global Containers page loads every Server (limit: 0), hides batch
  // actions until loaded / when only Incus rows exist, and disables
  // selection for Incus rows.
  const containersPage = readFileSync(
    new URL("../pages/containers.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    containersPage,
    /const servers = useRead\("ListServers",\s*\{\s*limit:\s*0\s*\}\)\.data;/,
  );
  assert.match(
    containersPage,
    /const incusServers = useMemo\(\(\) => incusServerIds\(servers\), \[servers\]\);/,
  );
  assert.match(
    containersPage,
    /hasSelectableContainers\(containers, incusServers\)/,
  );
  assert.match(
    containersPage,
    /selectableContainerKeys\(containers, incusServers, dockerSelectKey\)/,
  );
  assert.match(
    containersPage,
    /\{hasSelectable && <DockerBatchExecutions type="Container" \/>\}/,
  );
  assert.match(containersPage, /selectOptions=\{\s*hasSelectable\s*\?/);
  assert.match(
    containersPage,
    /canSelectRow: \(row\) =>\s*Boolean\(\s*incusServers &&\s*!incusServers\.has\(row\.original\.server_id \?\? ""\),\s*\)/,
  );

  // Server Images tab hides batch delete and row selection on Incus.
  const serverImages = readFileSync(
    new URL("../resources/server/docker/images.tsx", import.meta.url),
    "utf8",
  );
  assert.match(serverImages, /const incus = useIsIncusServer\(id\);/);
  assert.match(serverImages, /const canDelete = allowImageDelete\(incus\);/);
  assert.match(
    serverImages,
    /\{canDelete && <DockerBatchExecutions type="Image" \/>\}/,
  );
  assert.match(serverImages, /selectOptions=\{\s*canDelete\s*\?/);

  // Image detail page hides Delete Image button on Incus.
  const imagePage = readFileSync(
    new URL("../pages/docker/image.tsx", import.meta.url),
    "utf8",
  );
  assert.match(imagePage, /const incus = useIsIncusServer\(serverId\);/);
  assert.match(imagePage, /const canDelete = allowImageDelete\(incus\);/);
  assert.match(imagePage, /executions=\{\s*canDelete &&\s*unused && \(/);

  // NewTerminal picker omits attach and forces Exec on Incus.
  const newTerminalPicker = readFileSync(
    new URL("../components/terminal/new.tsx", import.meta.url),
    "utf8",
  );
  assert.match(newTerminalPicker, /const incus = useIsIncusServer\(serverId\);/);
  assert.match(
    newTerminalPicker,
    /const allowAttach = allowContainerAttach\(incus\);/,
  );
  assert.match(
    newTerminalPicker,
    /const visibleCommands = terminalCommands\(commands, isServer, incus\);/,
  );
  assert.match(
    newTerminalPicker,
    /effectiveContainerTerminalMode\(/,
  );

  // Global New Terminal dialog hides Mode selector and forces Exec on Incus.
  const newTerminalPage = readFileSync(
    new URL("../pages/terminals/new.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    newTerminalPage,
    /mode: effectiveContainerTerminalMode\(baseRequest\.mode, !showMode\)/,
  );
  assert.match(
    newTerminalPage,
    /const incus = useIsIncusServer\(params\.server\);[\s\S]*?showMode=\{allowContainerAttach\(incus\)\}/,
  );
  assert.match(
    newTerminalPage,
    /const stackServerId = useStack\(params\.stack\)\?\.info\.server_id;[\s\S]*?const incus = useIsIncusServer\(stackServerId\);[\s\S]*?showMode=\{allowContainerAttach\(incus\)\}/,
  );
});
