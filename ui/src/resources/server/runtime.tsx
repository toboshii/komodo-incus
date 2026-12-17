import { useRead } from "@/lib/hooks";
import { useServer } from ".";
import { useIsServerAvailable } from "./hooks";
import { Badge, Group, HoverCard, List, Stack, Text } from "@mantine/core";
import { ICONS } from "@/lib/icons";
import { Types } from "komodo_client";
import { hexColorByIntention } from "mogh_ui";

/** Whether the Stacks of the Server run on Incus rather than Docker. */
export function useIsIncusServer(id: string | undefined) {
  return (
    useServer(id)?.info.container_runtime === Types.ContainerRuntime.Incus
  );
}

/** The container runtime of a Server, shown when it isn't Docker. */
export function RuntimeBadge({ serverId }: { serverId: string | undefined }) {
  const incus = useIsIncusServer(serverId);
  if (!incus) return null;
  return (
    <Badge variant="light" color="orange">
      Incus
    </Badge>
  );
}

/**
 * The container runtime of a Server with its versions, and what its
 * host is missing. Nothing for Docker.
 */
export default function ServerRuntime({ id }: { id: string }) {
  const incus = useIsIncusServer(id);
  const available = useIsServerAvailable(id);
  const info = useRead(
    "GetPeripheryInformation",
    { server: id },
    { enabled: incus && available, refetchInterval: 30_000 },
  ).data;
  if (!incus) return null;
  const warnings = info?.runtime_warnings ?? [];
  return (
    <HoverCard width={400} position="bottom-start">
      <HoverCard.Target>
        {/* Focusable: the card also opens on keyboard focus. */}
        <Group gap="xs" wrap="nowrap" tabIndex={0}>
          <RuntimeBadge serverId={id} />
          {warnings.length > 0 && (
            <ICONS.Alert size="1rem" color={hexColorByIntention("Warning")} />
          )}
        </Group>
      </HoverCard.Target>
      <HoverCard.Dropdown>
        <Stack gap="xs">
          <Text>
            Incus <b>{info?.incus_version ?? "Unknown"}</b>
          </Text>
          <Text>
            incus-compose <b>{info?.incus_compose_version ?? "Unknown"}</b>
          </Text>
          {warnings.length > 0 && (
            <List size="sm">
              {warnings.map((warning) => (
                <List.Item key={warning}>{warning}</List.Item>
              ))}
            </List>
          )}
        </Stack>
      </HoverCard.Dropdown>
    </HoverCard>
  );
}
