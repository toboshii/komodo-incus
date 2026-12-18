import { serverVersionMismatch } from "@/lib/server-version";
import { atom, useAtom } from "jotai";
import { ReactNode, useMemo } from "react";
import { useServer } from "..";
import { Types } from "komodo_client";
import { useLocalStorage } from "@mantine/hooks";
import { Section } from "mogh_ui";
import { Center, Stack, Tabs, Text } from "@mantine/core";
import {
  MobileFriendlyTabsSelector,
  TabNoContent,
} from "mogh_ui";
import { serverStateIntention } from "@/lib/color";
import ServerContainers from "./containers";
import ServerNetworks from "./networks";
import { ICONS } from "@/lib/icons";
import ServerVolumes from "./volumes";
import ServerImages from "./images";
import {
  activeServerDockerView,
  ServerDockerView,
  serverDockerViews,
} from "@/lib/server-runtime";
import { useIsIncusServer } from "../runtime";
import { useRead } from "@/lib/hooks";

const searchAtom = atom("");
export function useServerDockerSearch() {
  return useAtom(searchAtom);
}

export default function ServerDockerResources({
  id,
  titleOther,
}: {
  id: string;
  titleOther: ReactNode;
}) {
  const coreVersion = useRead("GetVersion", {}).data?.version;
  const info = useServer(id)?.info;
  const incus = useIsIncusServer(id);
  const state = info?.state ?? Types.ServerState.NotOk;
  const [storedView, setView] = useLocalStorage<ServerDockerView>({
    key: "server-info-view-v1",
    defaultValue: "Containers",
  });
  const view = activeServerDockerView(storedView, incus);

  const tabsNoContent = useMemo<TabNoContent[]>(() => {
    const allTabs: Record<ServerDockerView, TabNoContent> = {
      Containers: {
        value: "Containers",
        icon: ICONS.Container,
      },
      Networks: {
        value: "Networks",
        icon: ICONS.Network,
      },
      Volumes: {
        value: "Volumes",
        icon: ICONS.Volume,
      },
      Images: {
        value: "Images",
        icon: ICONS.Image,
      },
    };
    return serverDockerViews(incus).map((v) => allTabs[v]);
  }, [incus]);

  if ([Types.ServerState.NotOk, Types.ServerState.Disabled].includes(state)) {
    return (
      <Section titleOther={titleOther}>
        <Center h="20vh">
          <Stack align="center" justify="center" gap="0">
            <Text fz="h2">Server unreachable</Text>
            <Text c="dimmed">
              Container resources are not available
            </Text>
          </Stack>
        </Center>
      </Section>
    );
  }


  const Selector = (
    <MobileFriendlyTabsSelector
      tabs={tabsNoContent}
      value={view}
      onValueChange={(value) => setView(value as ServerDockerView)}
    />
  );

  let View = Selector;
  switch (view) {
    case "Containers":
      View = <ServerContainers id={id} titleOther={Selector} />;
      break;
    case "Networks":
      View = <ServerNetworks id={id} titleOther={Selector} />;
      break;
    case "Volumes":
      View = <ServerVolumes id={id} titleOther={Selector} />;
      break;
    case "Images":
      View = <ServerImages id={id} titleOther={Selector} />;
      break;
  }

  return (
    <Section titleOther={titleOther}>
      <Tabs
        color={serverStateIntention(
          state,
          serverVersionMismatch(coreVersion, info?.version),
        )}
        value={view}
      >
        {View}
      </Tabs>
    </Section>
  );
}
