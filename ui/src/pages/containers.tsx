import {
  useDebouncedTermSearch,
  useDockerSelectionState,
  useRead,
  useTagsFilter,
} from "@/lib/hooks";
import { keepPreviousData } from "@tanstack/react-query";
import { Types } from "komodo_client";
import { ICONS } from "@/lib/icons";
import { DataTable } from "mogh_ui";
import { Page } from "mogh_ui";
import { Group, Stack } from "@mantine/core";
import { useEffect, useMemo, useState } from "react";
import { SearchInput } from "mogh_ui";
import TagsFilter from "@/components/tags/filter";
import ResourceMultiSelector from "@/resources/multi-selector";
import ListPagination from "@/components/list-pagination";
import DockerBatchExecutions from "@/components/docker/batch-executions";
import { containerColumns } from "@/components/docker/container-columns";
import { dockerSelectKey } from "@/lib/docker-selection";
import {
  hasSelectableContainers,
  incusServerIds,
  selectableContainerKeys,
} from "@/lib/server-runtime";

const CONTAINER_SORT_KEYS = Object.values(Types.ContainerSortBy);

export default function Containers() {
  const [selectedServers, setSelectedServers] = useState<string[]>([]);

  const [page, setPage] = useState(0);

  const { search, setSearch, terms } = useDebouncedTermSearch({
    onUpdate: () => setPage(0),
  });

  const tags = useTagsFilter();

  // Server side sort, passed up from the table.
  const [sort, setSort] = useState<{
    sort_by?: Types.ContainerSortBy;
    sort_desc?: boolean;
  }>({});

  // Set to page 0 whenever any filter or the sort changes,
  // otherwise the query can point past the last page and come back empty.
  useEffect(() => {
    setPage(0);
  }, [selectedServers, tags, sort.sort_by, sort.sort_desc]);

  const containersData = useRead(
    "ListAllContainers",
    {
      terms,
      servers: selectedServers,
      tags,
      page,
      sort_by: sort.sort_by,
      sort_desc: sort.sort_desc,
    },
    {
      refetchInterval: 15_000,
      // Keep the previous rows visible while fetching after a query key
      // change (page / sort / search / filters) to prevent table flashing.
      placeholderData: keepPreviousData,
    },
  ).data;
  // A stable empty list while loading, for the table memo below.
  const containers = useMemo(() => containersData ?? [], [containersData]);

  const servers = useRead("ListServers", { limit: 0 }).data;
  const incusServers = useMemo(() => incusServerIds(servers), [servers]);
  const hasSelectable = useMemo(
    () => hasSelectableContainers(containers, incusServers),
    [containers, incusServers],
  );

  // The selectable (non-Incus) rows of the page shown only
  // (lib/docker-selection.ts): the pages are fetched by Core, so rows
  // picked on another page (or before a filter changed) aren't shown,
  // and Periphery refuses container actions on Incus Servers.
  const rowKeys = useMemo(
    () =>
      selectableContainerKeys(containers, incusServers, dockerSelectKey),
    [containers, incusServers],
  );
  const selectionState = useDockerSelectionState(
    "Container",
    hasSelectable ? rowKeys : undefined,
  );

  const Table = useMemo(() => {
    return (
      <DataTable
        data={containers}
        tableKey="containers-page-v1"
        manualSorting
        onSortingStateChange={(sorting) => {
          const sort = sorting.find((s) =>
            CONTAINER_SORT_KEYS.includes(s.id as Types.ContainerSortBy),
          );
          setSort(
            sort
              ? {
                  sort_by: sort.id as Types.ContainerSortBy,
                  sort_desc: sort.desc,
                }
              : {},
          );
        }}
        selectOptions={
          hasSelectable
            ? {
                selectKey: ({ server_id, name }) =>
                  dockerSelectKey(server_id, name),
                state: selectionState,
                canSelectRow: (row) =>
                  Boolean(
                    incusServers &&
                      !incusServers.has(row.original.server_id ?? ""),
                  ),
              }
            : undefined
        }
        // Sorted by Core (`ContainerSortBy`), no sortFn of its own.
        columns={containerColumns({ withServer: true })}
      />
    );
  }, [containers, hasSelectable, incusServers, selectionState]);

  return (
    <Page
      title="Containers"
      icon={ICONS.Container}
      description="See containers across all servers."
    >
      <Stack>
        <Group w={{ base: "100%", xs: "fit-content" }}>
          <ResourceMultiSelector
            type="Server"
            value={selectedServers}
            onChange={setSelectedServers}
          />
          {hasSelectable && <DockerBatchExecutions type="Container" />}
          <SearchInput value={search} onSearch={setSearch} />
          <TagsFilter />
          <ListPagination
            page={page}
            setPage={setPage}
            count={containers.length}
          />
        </Group>

        {Table}
      </Stack>
    </Page>
  );
}
