# Feature gap

[Overview](../README.md) · Related: [incus-compose.md](incus-compose.md), [komodo-touchpoints.md](komodo-touchpoints.md)

**Works**: little or no change. **Adapter**: new Periphery or Core code. **No**: not possible, or out of scope.

## Stacks

| Feature | Verdict | Phase | Notes |
|---|---|---|---|
| Files from UI, git or host; env files; several compose files | Works | 1 | A comma in a path breaks, because incus-compose splits values on commas |
| Variables, secrets, masking | Works | 1 | `config` output is ordinary compose YAML |
| Pre and post deploy commands | Works | 1 | |
| Deploy, partial deploy | Adapter | 1 | `up -d -- service` |
| Force recreate | Adapter | 1 | `--recreate`; it runs `down` first, so there is more downtime |
| Pull | Adapter | 1 | Same flags. Registry login is separate |
| Build on deploy | Adapter | 1 | Needs podman, buildah or docker on the host |
| Destroy before deploy, project rename | Adapter | 1 | No `rm`: use `down --no-deps --no-networks`. The old project needs its deploy record |
| Cancel a deploy | Adapter | 1 | Works as a kill. Deploy again to recover |
| Start, stop, restart, pause | Adapter | 1 | Needs the files, and a time unit on `--timeout` |
| Destroy, delete Stack | Adapter | 1 | As above, plus a check of what is left |
| State, project missing | Adapter | 1 | From the REST API and labels |
| Health | Adapter | 1 | From `user.healthcheck.status`; needs `ic-healthd` |
| Logs, log search | Adapter | 2 | Needs the [collector](../design.md#logs): reading removes lines from Incus |
| Log timestamps, history | Adapter | 2 | From the collector: read time, and from its first run on |
| Run a service once | Adapter | 2 | No `--env-from-file`; `--rm` with `-d` is refused |
| Compose command wrapper | Adapter | 2 | Needs `--os-env` |
| Update check, auto-update | Adapter | 3 | Different digest kind |
| Registry account | Adapter | 3 | Incus remote with a credentials helper, not `docker login` |
| Webhooks, procedures, schedules, resource sync, permissions, stack alerts | Works | 1 | They act on Stack state and executions |

## Servers and containers

| Feature | Verdict | Phase | Notes |
|---|---|---|---|
| Host stats and alerts | Works | 1 | Not related to Docker |
| Runtime-unavailable alert | Adapter | 1 | Text names Docker |
| Container exec | Adapter | 2 | `incus exec` |
| Container attach | **No** | | `incus console` behaves differently; hide it |
| Container stats | Adapter | 2 | CPU needs two samples |
| Inspect container | Adapter | 2 | Partly filled |
| Networks, images, volumes pages | Adapter | 4 | Fields map only partly. Phase 1 needs a minimal image list for image names |
| Prune | Adapter | 4 | Must do nothing until then |

## Other resources

| Feature | Verdict | Notes |
|---|---|---|
| Deployments | **No** | `docker run` has no incus-compose equivalent. Use a one-service Stack |
| Build resources | Works, on Docker | Build and push on a Docker host; Incus pulls from the registry |
| Swarm | **No** | Docker only |

## Compose features incus-compose does not support

`extends`, external secrets and configs, `links`, `external_links`, `network_mode: host` and `service:*`, custom network and volume drivers, `deploy.resources.reservations`, `deploy.endpoint_mode`, `deploy.rollback_config`. Sources: `ic:docs/root/compose-compatibility/index.md:69-94`, `ic:docs/root/compose-compatibility/networks.md:29-33`. Taken from its docs, not tested.

## Compose settings Komodo refuses before creating an Incus project

When Komodo cannot be sure it reads `x-incus` project config or the network driver the same way as `incus-compose`, it refuses the deploy before writing a deploy record or creating an Incus project (see [Design rule 10](../design.md#rules-the-code-must-follow)):

- Any `$` (including `$$`) in top-level `x-incus` or `x-incus-compose` network driver settings.
- YAML merge keys (`<<`), YAML tags (`!reset`, `!!str`, etc.), YAML aliases (`*`), or values other than plain strings, booleans, or decimal integers (`null`, floats, leading-zero/non-decimal integers, underscored numbers, bare dates, sequences/mappings) in those settings.
- Disagreeing `x-incus-compose.network.driver` and `x-incus-compose.network-driver`, or unknown drivers.
- Multi-document YAML files containing those settings, or `_pre.yaml`/`_post.yaml` files in the incus-compose config directory containing those settings.
- When the project would get `features.networks=true` (OVN hosts only): published port NAT (`x-incus-compose.nat: true`), `--network-driver` in `extra_args`, `INCUS_COMPOSE_NETWORK_DRIVER`, `include`, `extends`, or unreadable port definitions.
