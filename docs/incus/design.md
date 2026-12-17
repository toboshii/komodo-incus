# Design

[Overview](README.md) · Next: [plan.md](plan.md)

This page is a recommendation. The facts behind it are in [reference/](reference/).

## Shape

```
Komodo Core ── existing requests ──► Periphery (container_runtime = "incus")
                                       ├─ changes ─► incus-compose CLI ─► incusd
                                       ├─ reads ───► Incus REST API (unix socket)
                                       └─ exec ────► incus exec
```

1. **The runtime belongs to the agent.** `PeripheryConfig` gets `container_runtime`, default `docker`. The agent reports it in `PeripheryInformation`, so Core and the UI can show it.
2. **The CLI makes every change.** incus-compose owns recreation, networks, volumes, DNS and health markers.
3. **The REST API answers every read.** One call returns all instances with their labels, state and health. The incus-compose read commands need compose files, and `ls` is **[main]** only.
4. **The agent returns Docker-shaped data** in the existing list types. Core's state, alert and update logic stays as it is.

## Why an agent setting

The two researchers split on this: one proposed a setting per Stack, the other per Server. An agent setting keeps the main benefit of per Server and needs less.

| | Per Stack | Per Server (database) | **Per agent (config file)** |
|---|---|---|---|
| Docker and Incus on one host | One agent | Two agents | Two agents |
| Database or TOML changes | Stack field, redeploy rules | Server field | None |
| Poll payload | Two sets of lists, split in Core | Unchanged | Unchanged |
| Server pages, prune, alerts | Must handle two runtimes at once | One runtime | One runtime |
| Wrong setting possible | Yes: an old agent deploys to Docker | Yes: Core and agent can disagree | Hardly: the agent states what it is |
| Upstream merge conflicts | Highest | Low | Lowest |

There is a precedent: `legacy_compose_cli` already selects the compose binary in the agent config (`client/core/rs/src/entities/config/periphery.rs:320`).

**The cost:** a host that runs both needs a second agent with its own name, port and root directory. It then appears as two Servers, and host stats and host alerts are doubled.

**Decided (D1):** no host needs both, so this cost does not apply. If that changes, a Stack field can still be added later.

## Rules the code must follow

Each rule prevents a fault found in the source.

1. **Never stop an instance through REST alone.** Tested: a plain `incus stop` was undone after about 20 seconds. `ic-healthd` restarts a watched instance unless `user.healthcheck.stopped` is set (`ic:cmd/ic-healthd/checker/instance.go:496`). `incus-compose stop` and `pause` set it.
2. **Always give incus-compose the files.** Core sends only a project name and a command for start, stop and destroy (`client/periphery/rs/src/api/compose.rs:187-195`). incus-compose loads the compose file first (`ic:cmd/incus-compose/util.go:74`). So Periphery keeps a [deploy record](#deploy-record).
3. **Check the result of `down`.** Tested: with a protected instance left behind, it still exits 0 (`ic:cmd/incus-compose/down.go:157-199`). List what is left and fail the log if a requested instance remains.
4. **Never feed `config` output back in.** incus-compose writes `pa$$word` as `pa$word`. A second load reads that as `pa`. Reproduced on v1.4.2 and main; Docker Compose keeps `$$`.
5. **Compare digests of the same kind.** Komodo hashes the tag's multi-platform index (`bin/periphery/src/docker/image.rs:198-235`). incus-compose records the digest for one platform (`ic:client/resource_image_oci.go:59-97`). A direct comparison always reports an update, so auto-update would redeploy again and again.
6. **Leave existing projects alone (D8).** incus-compose adopts an existing Incus project of the same name without checking who made it. Deploy only if the project does not exist yet, or if Periphery has a deploy record for it. This also protects `default`, `incus-compose` and `incus-compose-cache`. Refuse names that collide after `_` becomes `-`, such as `my_app` and `my-app` (`ic:client/names.go:13-17`).
7. **Touch only projects with a deploy record.** Never prune, stop or open a terminal in anything else, stacks started by hand with incus-compose included. The `user.incus-compose.managed` mark is not enough: those stacks and the `incus-compose` system project carry it too.
8. **Be the only log reader.** Reading a log removes it from Incus. See [Logs](#logs).
9. **Always name the remote.** incus-compose uses the default remote of the user it runs as, which can be another host. Set `INCUS_REMOTE=local` and `INCUS_SOCKET`.
10. **Refuse what is not supported.** Deployments, Swarm, builds and Docker prune requests return a clear error, or do nothing for the daily image prune, which is on by default (`bin/core/src/helpers/prune.rs:60-93`). Before writing a deploy record or creating an Incus project, Periphery also refuses compose settings it cannot be sure it reads the same way as incus-compose (never printing setting values in errors):
    - `$` (including `$$`) in top-level `x-incus` keys/values or `x-incus-compose` network driver settings (variables elsewhere in the compose file still work).
    - YAML merge keys (`<<`), YAML tags (`!reset`, `!!str`, etc.), YAML aliases (`*`), or values other than plain strings, booleans, or decimal integers (e.g. `null`, floats/scientific notation, leading-zero/non-decimal integers like `0755`/`0x10`, underscored numbers like `1_000`, bare ISO dates, or mappings/sequences) inside `x-incus` or `x-incus-compose` network driver settings.
    - `x-incus-compose.network.driver` and `x-incus-compose.network-driver` when they disagree (within one file or across files), or an unknown network driver.
    - Multi-document YAML files (`---`) when any document sets `x-incus` or `x-incus-compose` network driver settings (multi-document files without those settings deploy normally).
    - `_pre.yaml` / `_post.yaml` (and `local_pre.yaml` / `local_post.yaml`) files in the incus-compose config directory when they set `x-incus` or `x-incus-compose` network driver settings.
    - On hosts where the new Incus project would get `features.networks=true` (OVN hosts): published ports asking for NAT (`x-incus-compose.nat: true`), `--network-driver` in `extra_args`, `INCUS_COMPOSE_NETWORK_DRIVER` in the environment, top-level `include`, service `extends`, or any port/service structure Komodo cannot inspect for NAT. Bridge-only hosts are not affected.

## Deploy record

At each deploy, Periphery writes a small JSON file per project, mode 0600. It is in `{root_directory}/incus/records/`. It holds the run directory, compose files, env files, incus-compose version and time. It holds no secret values.

The record alone is not enough. If someone deletes the Incus project and makes a new one with the same name, the record still matches. So Periphery also writes the record ID on the Incus project, as `user.komodo.record`, and refuses a project without it.

Write the record before the first command that can create the project. `up`, `pull`, `build` and even `down` create a missing one. `start`, `stop`, `restart` and `pause` do not.

Lifecycle and log requests use it to rebuild `-P`, `-f` and `--env-file`. With it, the existing `ComposeExecution` request needs no change. Periphery translates the few commands Core builds (`bin/core/src/stack/execute.rs:155-293`) with a strict parser, and refuses anything else.

If the files are gone but the record is there, Periphery may stop (not built yet) that project's instances over REST, after it sets the healthd marker. If the record is gone, Periphery changes nothing and says why.

## Logs

Tested on Incus 7.7:

- Reading a running container's console log **removes** what was read. The next read returns only newer lines.
- A full 128 KB buffer can fail with `message too long`. Its content is then lost.
- `incus-compose logs` and `incus console --show-log` read the same buffer.

So Periphery cannot read logs on demand. It needs a collector:

1. Poll the console of every running instance that has a deploy record, every 2 seconds. In a test this caught all 2,333 lines with no gap.
2. Add the read time to each line, and append it to a size-limited file per instance.
3. Answer Komodo's log, tail and search requests from those files.

This gives more than the 128 KB first expected: history across restarts, and approximate timestamps. Two limits remain. A container that writes more than 128 KB between polls loses lines. Anyone who runs `incus-compose logs` takes lines away from Komodo.

The bug was reported as [lxc/incus#4408](https://github.com/lxc/incus/issues/4408). A bot closed it because it was not filed through the web form, so no maintainer answered.

## Host setup

incus-compose needs some setup that Periphery should check and report, not do silently:

- **An address for the sidecars.** When `core.https_address` names no host (`:8443`) and incus-compose uses the unix socket, `up` fails until it gets `--healthd-incus https://HOST:8443`.
- **The DNS sidecar, once per host.** `up` has no option for its address. Run `incus-compose dns up --incus https://HOST:8443` first.
- **Periphery settings.** Set `incus_sidecar_url` to the same address, and `incus_helper_version` to the helper images to use. Periphery then passes both to incus-compose.
- **Helper images.** A main build looks for helper images that are not published. Build it with a release version set, or set `INCUS_COMPOSE_HEALTHD_IMAGE`, `INCUS_COMPOSE_DNS_IMAGE` and `INCUS_COMPOSE_SLEEP_IMAGE`. The 1.4.2 images worked with `19cc65a`.

A `core.https_address` that names a host, such as `10.77.0.1:8443`, should remove the first two steps (from the source, UNVERIFIED).

## Names and matching

Incus instance names are unique only inside a project, so two stacks can both have `web-1`. Core needs a name per Server, and it expects `{project}-{service}-{n}`.

- **Name:** build it from the labels as `{project}-{service}-{n}`. This keeps Core's matching, and it passes the terminal name check (`bin/periphery/src/api/terminal.rs:205-217`). A `project:instance` form would fail both.
- **ID:** use `volatile.uuid`, which is unique across servers and projects.
- **Service:** add an optional `compose_service` to `ContainerListItem`, filled from the service label, and let Core prefer it over name matching. This covers names that incus-compose changes: `_` becomes `-`, and names over the length limit become a hash (`ic:client/names.go:23-40`). Docker has the same kind of label, so the change is useful upstream too.
- **Resolving:** Periphery maps a name or ID back to project and instance. If a name matches two instances, it refuses and asks for the ID.
- **Hidden:** leave out projects without a deploy record, sidecars, one-off runs and temporary instances. Their labels are in [reference/incus-compose.md](reference/incus-compose.md#labels).

## Options rejected

| Option | Why not |
|---|---|
| Fake `docker` binary and API | Smallest Komodo diff, but names, digests, logs and API types must all be imitated. Podman, which is far closer to Docker, still breaks this way: Komodo issues [#504](https://github.com/moghtech/komodo/issues/504), [#1008](https://github.com/moghtech/komodo/issues/1008), [#1332](https://github.com/moghtech/komodo/issues/1332) |
| Incus REST API only | Means writing a compose engine again: health, DNS, volumes, change detection |
| Go helper using incus-compose as a library | The up and down logic is in `package main`, so it cannot be imported. Adds a second build and an unstable API |
| A setting per Stack | See the table above. The best fallback if hosts ever need both runtimes |

## Upstream

The incus-compose author offered to help build this in [moghtech/komodo#1551](https://github.com/moghtech/komodo/issues/1551) on 2026-07-30. No maintainer has answered. A merged upstream version would end the fork's maintenance cost, so it is worth sharing this design there. Do not wait for a reply.
