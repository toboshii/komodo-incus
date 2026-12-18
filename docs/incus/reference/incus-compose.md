# incus-compose reference

[Overview](../README.md) · Related: [feature-gap.md](feature-gap.md)

Facts at `19cc65a`. **[main]** means not in v1.4.2. **[RUN]** means reproduced offline with binaries of both versions. **[LIVE]** means tested on Incus 7.7.

- [Commands](#commands)
- [Exit codes and cancellation](#exit-codes-and-cancellation)
- [Files, environment, names](#files-environment-names)
- [How a stack maps to Incus](#how-a-stack-maps-to-incus)
- [Labels](#labels)
- [Server, access, registries](#server-access-registries)
- [Incus REST API](#incus-rest-api)

## Commands

Every command except `ls` loads the compose file (`ic:cmd/incus-compose/util.go:74`). It also looks in parent folders **[LIVE]**.

| Komodo runs | incus-compose | Difference |
|---|---|---|
| `ls --all --format json` | Same **[main]** | v1.4.2 has no `ls` **[RUN]**. `ConfigFiles` is always empty |
| `-p P -f F --env-file E config` | Same | Works offline. Does not escape `$` **[RUN]** |
| `build` | `build` | Uses podman, buildah or docker. Docker-only flags fail |
| `pull --ignore-buildable` | Same | |
| `up -d --force-recreate` | `up -d --recreate` | `--force-recreate` is refused **[RUN]**. `--recreate` runs `down` first (`ic:cmd/incus-compose/up.go:308-330`) |
| `up --remove-orphans`, `down --remove-orphans` | Same **[main]** | Refused by v1.4.2 **[RUN]** |
| `down --timeout 10` | `down --timeout 10s` | A bare number is refused **[RUN]** |
| `rm -sf -- S` | `down --no-deps --no-networks S` | There is no `rm` |
| `start`, `stop`, `restart`, `pause`, `unpause` | Same names | Need the files |
| `logs --tail N --timestamps` | `logs` | Neither flag exists; `--tail` **[RUN]**. Read errors are hidden, exit 0 (`ic:cmd/incus-compose/logs.go:290-298`) |
| `run --rm --env-from-file F` | `run --rm -e K=V` | No `--env-from-file`. `--rm` with `-d` is refused **[RUN]** |
| `docker exec -it` | `exec`, or `incus exec` | `exec` starts the local `incus` client |
| `docker stats` | `top` | A table for people. Use REST |

`ps --format json` uses its own schema and has no health field (`ic:cmd/incus-compose/ps.go:100-111`). `list --format json` has health.

## Exit codes and cancellation

- 0 is success and 1 is any error. `run` returns the command's own code.
- `down` logs failed stops and deletes as warnings and exits 0 (`ic:cmd/incus-compose/down.go:157-199`). When `up --recreate` calls it, errors are reported.
- `up -d` has no signal handling. Komodo cancels with SIGTERM, then SIGKILL after 10 seconds (`lib/command/src/lib.rs:380-401`). Operations already sent to Incus continue **[LIVE]**.
- Ctrl-C during an attached `up` deletes instances in v1.4.2 and only stops them on main ([#296](https://github.com/lxc/incus-compose/issues/296)). Always pass `-d`.

## Files, environment, names

- `-f`, `--env-file` and `--profile` can be repeated. Values are also split on commas.
- `compose.incus.yaml` next to `compose.yaml` is merged automatically (`ic:cmd/incus-compose/main.go:107-124`).
- `--env-file` replaces `.env`, as in Docker Compose.
- The process environment is ignored unless `-E` / `--os-env` is set.
- The Incus project name is the compose name with `_` changed to `-` (`ic:client/names.go:13-17`).
- An existing Incus project of that name is adopted, and missing config keys are added to it (`ic:client/global_client.go:707-717`, `ic:client/global_client.go:1028-1041`).

## How a stack maps to Incus

| Compose | Incus | Source |
|---|---|---|
| Project | One Incus project | `ic:client/names.go:13-17` |
| Service replica | Instance `{service}-{n}`, or `container_name`. No project prefix | `ic:project/instance.go:1520-1533` |
| Long names | A 32-character hash | `ic:client/names.go:23-40` |
| Network | `{project}-{network}` up to 13 characters, else `ic-{hash}` | `ic:docs/root/compose-compatibility/differences.md:176-183` |
| Volume | Custom volume `vol-{name}`, kept by `down` | `ic:docs/root/compose-compatibility/volumes.md:42-61` |
| Image | Cached in project `incus-compose-cache`, then copied to the stack's project | `ic:docs/root/getting-started/index.md:39-49` |
| Image digest | Property `oci.digest` **[main]**, the digest for one platform | `ic:client/resource_image_oci.go:59-97` |
| Healthcheck, restart policy | Done by the `ic-healthd` sidecar, not by Incus | `ic:docs/root/healthd.md:18-33` |

The root file system of a container resets on every restart. Only volumes and mounts are kept (`ic:docs/root/compose-compatibility/volumes.md:123-127`).

Upgrades can need action. Instances made by some older versions are not watched by healthd until one more `up` (`ic:docs/root/healthd.md:139-146`).

## Labels

| Key | Meaning |
|---|---|
| `user.incus-compose.managed=true` | Created by incus-compose. Also set on its own `incus-compose` project |
| `user.image_alias` | Image name as written in the compose file |
| `user.label.incus-compose.project` | Original project name, before `_` is changed |
| `user.label.incus-compose.service` | Original service name |
| `user.label.<key>` | The service's own compose labels |
| `user.healthcheck.status` | `unknown`, `starting`, `healthy`, `unhealthy` or `stopped` |
| `user.healthcheck.stopped=true` | Stopped on purpose, so healthd must not restart it |
| `user.healthcheck.daemon` | **Hide:** the `ic-healthd` sidecar |
| `user.dns.scope` | **Hide:** the `ic-dns` sidecar |
| `user.incus-compose.oneoff`, `user.incus-compose.temp` | **Hide:** one-off and temporary instances |

## Server, access, registries

- **Version:** the docs ask for Incus 7.5 or later, or 7.0.2 LTS (`ic:docs/root/getting-started/index.md:22-26`). The code refuses only servers without `oci_network_config`, added in 7.2; some features need the 7.5 extension (`ic:shared/incus.go:5-7`). Use the documented minimum.
- **`core.https_address` must be set** while the image cache is on, even over the unix socket (`ic:client/global_client.go:472-477`). With `--image-cache ""` it connects, but health checks are skipped. If it names no host, the sidecars need an explicit address over the unix socket (`ic:cmd/incus-compose/sidecar.go:113-139`) **[LIVE]**.
- **Bind mounts** are opened by incusd on its own host (`ic:docs/root/getting-started/index.md:195-201`).
- **Restricted certificates** work if an administrator creates the project, cache and global project first (`ic:docs/root/getting-started/index.md:94-130`).
- **Registries:** docker.io, ghcr.io, quay.io, mcr.microsoft.com, registry.gitlab.com and codeberg.org work without setup. Any other must be added with `incus remote add --protocol oci`. `docker login` has no effect (`ic:docs/root/compose-compatibility/differences.md:14-66`).
- **As a library:** usable only from Go, and the up and down logic is in `package main`.

## Incus REST API

| Need | Endpoint |
|---|---|
| Instances with labels, state and health | `GET /1.0/instances?recursion=2&all-projects=true` |
| Managed projects | `GET /1.0/projects?recursion=1` |
| Images with `oci.digest` | `GET /1.0/images?recursion=1&all-projects=true` |
| Logs | `GET /1.0/instances/{name}/console?project={p}` |
| Metrics | `GET /1.0/metrics` |
| Events | `GET /1.0/events` |

- **Logs:** a running container returns an in-memory ring buffer, and the read empties it **[LIVE]**. See [Logs](../design.md#logs). A stopped one returns the console file, which held only unread lines **[LIVE]** ([source](https://github.com/lxc/incus/blob/v7.7.0/cmd/incusd/instance_console.go#L672-L760)). Incus sets the buffer to `auto` ([source](https://github.com/lxc/incus/blob/v7.7.0/internal/server/instance/drivers/driver_lxc.go#L814)), which liblxc defines as 128 KB ([source](https://github.com/lxc/lxc/blob/main/doc/lxc.container.conf.sgml.in#L892-L905)).
- **Identity:** `volatile.uuid` is unique across servers and projects ([source](https://github.com/lxc/incus/blob/v7.7.0/doc/config_options.txt#L3839-L3843)).
