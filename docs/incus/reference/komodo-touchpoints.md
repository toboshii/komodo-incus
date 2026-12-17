# Where Komodo assumes Docker

[Overview](../README.md) · Related: [feature-gap.md](feature-gap.md)

Komodo v2.4.0, `92fd75ded`.

## A Stack from deploy to status

| Step | What happens | Where |
|---|---|---|
| 1 | Core checks permission, loads the Stack, fills in secrets | `bin/core/src/api/execute/stack.rs:107`, `bin/core/src/stack/mod.rs:51-114` |
| 2 | Core sends `ComposeUp` with the whole Stack | `client/periphery/rs/src/api/compose.rs:155-171` |
| 3 | Periphery writes the files and logs in to the registry | `bin/periphery/src/stack/mod.rs:63-116` |
| 4 | `config`, then optional `build`, `pull` and `down` | `bin/periphery/src/api/compose.rs:467-604` |
| 5 | `up -d` | `bin/periphery/src/api/compose.rs:606-632` |
| 6 | Core polls; Periphery returns `DockerLists` | `bin/core/src/monitor/mod.rs:298-327`, `bin/periphery/src/api/poll.rs:21-141` |
| 7 | Core matches containers to services by name **and** compose project | `bin/core/src/stack/state.rs:40-69`, `bin/core/src/monitor/resources.rs:298-305` |

**Later actions carry no files.** Start, stop, pause and destroy send only `{project, command}`, run as `docker compose -p {project} {command}` (`bin/periphery/src/api/compose.rs:665-690`).

## Periphery

| Area | Assumption | Where |
|---|---|---|
| Compose binary, project list | `docker compose`, `compose ls` | `bin/periphery/src/docker/compose.rs:10-73` |
| Service names | `{project}-{service}` | `bin/periphery/src/docker/compose.rs:92-119` |
| Stack logs | `logs --tail N --timestamps`, search through grep | `bin/periphery/src/api/compose.rs:40-115` |
| Pull, run | CLI; `run` uses `--env-from-file` | `bin/periphery/src/api/compose.rs:218-334`, `bin/periphery/src/api/compose.rs:694-899` |
| Cancel cleanup | `docker ps` by compose label, `docker rm` | `bin/periphery/src/api/compose.rs:1089-1129` |
| API client | bollard | `bin/periphery/src/docker/mod.rs:34-40`, `bin/periphery/src/state.rs:158-188` |
| Container list | Docker states and `com.docker.compose.project` | `bin/periphery/src/docker/container.rs:15-141` |
| Stats | `docker stats` | `bin/periphery/src/docker/stats.rs:10-76` |
| Image digest | `docker buildx imagetools inspect --raw` | `bin/periphery/src/docker/image.rs:198-235` |
| Registry login | `docker login` | `bin/periphery/src/docker/mod.rs:75-120` |
| Container actions | `docker start`, `stop`, `rm`, prune, logs | `bin/periphery/src/api/container/mod.rs:41-445` |
| Terminals | `docker exec`, `docker attach`, name check | `bin/periphery/src/api/terminal.rs:93-217` |
| Networks, images, volumes, prune | bollard and CLI | `bin/periphery/src/api/docker.rs:135-374`, `bin/periphery/src/api/mod.rs:284` |
| Deployments | `docker run` | `bin/periphery/src/api/container/run.rs:90-210` |
| Builds | `docker buildx` | `bin/periphery/src/api/build/mod.rs:207-485` |
| Swarm | Swarm APIs and `docker stack` | `bin/periphery/src/api/swarm/`, `bin/periphery/src/docker/swarm.rs` |
| Container image | Installs the Docker CLI and plugins; mounts `docker.sock` | `bin/periphery/debian-deps.sh`, `compose/periphery.compose.yaml` |

## Core and shared types

| Area | Assumption | Where |
|---|---|---|
| Lifecycle commands | Docker flags built as strings | `bin/core/src/stack/execute.rs:155-293` |
| Delete Stack | `down --remove-orphans` | `bin/core/src/resource/stack.rs:496-501` |
| Project missing | Project absent from `compose ls` | `bin/core/src/resource/stack.rs:236-263` |
| Image match | `image_id` looked up in the image list | `bin/core/src/monitor/resources.rs:333-355` |
| Update check | Digest cached by image name only | `bin/core/src/helpers/image_digest.rs:35-71` |
| Terminals | Passes the container name | `bin/core/src/helpers/terminal.rs:460-498` |
| Daily prune | `PruneImages` on Servers with `auto_prune`, on by default | `bin/core/src/helpers/prune.rs:60-93` |
| Alerts | "Docker on {name}" | `bin/core/src/alert/content.rs:130-131` |
| Disk filter | `/var/lib/docker/volumes` | `bin/core/src/monitor/mod.rs:487-502` |
| Docker pages and actions | Container, image, network and volume requests | `bin/core/src/api/read/docker.rs`, `bin/core/src/api/execute/server.rs` |
| Resource sync | Fields that cause a redeploy are listed by hand. Matters only for a new Stack field | `bin/core/src/sync/deploy.rs:641-658` |
| Permissions | Nothing Docker-specific | `client/core/rs/src/entities/permission.rs:161-192` |

## Clients and UI

- TypeScript types are generated from Rust, then copied to the UI. The TOML schema is generated separately (`runfile.toml:27-46`).
- The Server page has a fixed "Docker" tab (`ui/src/resources/server/tabs.tsx:70`).
- Stack config hints name docker compose (`ui/src/resources/stack/config/index.tsx:191`).
