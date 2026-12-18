# Implementation plan

[Overview](README.md) · [Design](design.md) · [Open questions](open-questions.md)

Each phase gives something usable. Sizes are relative, not time estimates.

| Phase | Result | Size | Needs |
|---|---|---|---|
| 0. Prove the runtime | **Done 2026-12-17**, with a test stack | S | |
| 1. Deploy and see | **Done 2026-12-17.** Deploy, state, health, start, stop, destroy from Komodo | L | |
| 2. Daily operation | Logs, exec, stats, inspect, one-off runs | M | |
| 3. Updates and registries | Update badges, auto-update, private registries | M | D7 |
| 4. Views and polish | Networks, volumes, images, prune, container image | M, optional | D12, for prune |

**Keep the diff small.** Put Incus code in new files under `bin/periphery/src/incus/`. Give each existing resolver one early branch. v2.4.0 alone changed about 1,500 lines in `bin/periphery/src/api/compose.rs`, so large edits there will conflict.

## Phase 0: prove the runtime

Done. `19cc65a` works on Incus 7.7 with the 1.4.2 helper images, after the [host setup](design.md#host-setup). Results: [experiments](open-questions.md#experiment-results). Still worth doing: run one of your own stacks by hand.

## Phase 1: deploy and see

**Periphery**

| File | Work |
|---|---|
| `client/core/rs/src/entities/config/periphery.rs`, `bin/periphery/src/config/` | Add `container_runtime`, `incus_socket`, `incus_compose_path`, `incus_sidecar_url` and the helper image versions |
| `bin/periphery/src/incus/client.rs` | HTTP over the unix socket. `reqwest` 0.13.5 has `unix_socket` on Unix with no extra feature, but Periphery must add the dependency |
| `bin/periphery/src/incus/lists.rs` | Instances to `ContainerListItem`, projects with a deploy record to `ComposeProject`, images to `ImageListItem` |
| `bin/periphery/src/incus/compose.rs` | config, pull, build, up, down, lifecycle, flag translation, result checks |
| `bin/periphery/src/incus/record.rs` | The deploy record |
| `bin/periphery/src/api/poll.rs:21-53`, `bin/periphery/src/api/compose.rs` | One branch per resolver |
| Deployment, Swarm, build and prune resolvers | Refuse with a clear message; the image prune does nothing |

**Core and shared types.** Every new field is `#[serde(default)]`, so old agents and records keep working as Docker.

| Type | Change |
|---|---|
| `PeripheryInformation` (`client/core/rs/src/entities/server.rs:474`) | `container_runtime`, plus Incus and incus-compose versions |
| `ContainerListItem` (`client/core/rs/src/entities/docker/container.rs:21`) | `compose_service: Option<String>` |
| Service matching (`bin/core/src/monitor/resources.rs:298-305`) | Prefer `compose_service`; otherwise match by name as now |
| Docker-unavailable alert (`bin/core/src/alert/content.rs:130`) | Name the right runtime |

**UI.** Show a runtime badge on the Server and its Stacks. Change the Server's "Docker" tab title and the compose flag hints for Incus. Regenerate the TypeScript types and the TOML schema (`runfile.toml:27-46`).

**Not yet supported, so refuse it clearly:** registry accounts, update checks, the compose command wrapper.

**Check the host at startup:** Incus version, `core.https_address`, both sidecars. Report what is missing on the Server.

**After a cancelled deploy** the stack can be running, stopped or gone, depending on the moment. A new deploy recovered from every case tested. Say so in the log.

**Done when** a Stack on an Incus Server deploys, shows correct state and health, stays stopped when stopped, and leaves nothing behind when destroyed. A project that Komodo did not create must be refused.

### Result

Done on 2026-12-17. Tested from Core against a Debian 13 VM with Incus 7.7 and incus-compose `19cc65a`:

| Case | Result |
|---|---|
| Deploy, redeploy with a change, partial deploy, force recreate, destroy before deploy, rename | Works |
| Health | `starting`, then `healthy` |
| Stop | Still stopped after 40 seconds with `ic-healthd` running |
| Start, restart, pause, unpause, and stop, start and destroy of one service | Works |
| Destroy | No instance or network left. Volumes, cached images, the Incus project and the record stay (D6) |
| `down` that cannot delete an instance | Reported as failed, with the name of the instance |
| Cancel during `up` | A new deploy recovers, and so does destroy |
| Project made by hand, with or without incus-compose | All seven actions refused. Its config and instances were the same before and after |
| `col_app` and `col-app` | The second one is refused |
| Incus project deleted and made again by hand | Refused, through the mark on the project |
| Incus stopped | Stacks show Unknown, and the alert names Incus |

Not tested: builds from a Dockerfile, stacks from a Git repo or files on the host, published UDP ports, more than one replica, and a release build.

Differences from the plan above:

- Unsupported requests are refused in one place, `check_supported` in `bin/periphery/src/incus/mod.rs`. It is a list of what is allowed, so new upstream requests are refused until someone adds them.
- Stopping over REST when the compose files are gone is not built. The action fails and says why.
- A full destroy also deletes instances marked `user.incus-compose.temp`. A cancelled `up` leaves one, and `down` does not remove it.
- The UI hides the container and prune buttons on an Incus Server, because Periphery refuses them. The log view is still there and shows "No log." until phase 2.

## Phase 2: daily operation

- **Logs and search:** the [collector](design.md#logs) in `bin/periphery/src/incus/logs.rs`, with limits on file size and age. Build it first: until it runs, output is not kept. The Stack log view must not read the console itself.
- **Exec:** `incus exec --project P -t -- INSTANCE CMD`. Hide attach.
- **Stats:** CPU needs two samples of `state.cpu.usage`. Memory, network and process counts are in the same response.
- **Inspect:** fill Komodo's `Container` as far as the fields map.
- **One-off runs:** `run` has no `--env-from-file`. Avoid `-e KEY=VALUE`, which exposes secrets in the process list. Pass a temporary 0600 override file with an extra `-f`, with `$` escaped (UNVERIFIED). Refuse `--rm` with `-d`, as incus-compose does.
- **Command wrapper:** add `--os-env`, because incus-compose ignores the process environment by default.

## Phase 3: updates and registries

- **Digests:** write a small registry client in Rust. It must pick the host platform's entry from a multi-platform index, then compare it with the image's `oci.digest` property. Tested: the two are equal for nginx and busybox, and the index digest differs. An Incus host may have no Docker, so `docker buildx` cannot be relied on. `oci.digest` is **[main]**.
- **Cache:** Core caches the latest digest by image name only (`bin/core/src/helpers/image_digest.rs:35-71`). Add the runtime and platform to the key. Otherwise a Docker Server and an Incus Server that use the same image give each other wrong answers.
- **Private registries:** use an Incus config directory owned by Periphery, with a credentials helper. Never edit the user's `~/.config/incus`. The helper design is UNVERIFIED.
- Keep auto-update off for Incus until a test shows that one new image causes exactly one redeploy.

## Phase 4: views and polish

Networks, volumes and images for projects with a deploy record. Opt-in prune limited to projects with a deploy record. `/1.0/events` for faster state changes. A Periphery container image with `incus-compose` and the `incus` client.

## Packaging

| Where Periphery runs | Position |
|---|---|
| systemd on the Incus host | **Start here.** The system-wide service runs as root by default and can use the host's `incus` and `incus-compose` |
| Container on the Incus host | Later. Needs both binaries, the Incus socket, and the root directory mounted at the same path as on the host |
| Another host | Not supported at first. incusd opens bind mounts on its own disk, so the stack files would be missing |

Build incus-compose from one pinned main commit. Refuse builds without the commands this design needs, such as `ls` and `--remove-orphans`, and warn on untested commits. Move to a release once one contains them.

## Tests

- **Unit:** flag translation (`10` to `10s`, `--force-recreate` to `--recreate`), name and label mapping, foreign and colliding projects, log collection at the buffer edge, state and health mapping, digest selection, old-agent defaults.
- **Fixtures:** recorded Incus REST responses, plus offline `config` and `--help` checks against each supported incus-compose version.
- **End to end, in a disposable VM:** deploy, change, partial deploy, stop and wait for healthd, a forced `down` failure, cancel during `up`, rename, one auto-update.
- **Regression:** existing Docker tests must pass without changes.

## Working on this

- This machine has no Rust toolchain. Run `cargo` in the `rust:1.99.1-bookworm` image. Docker here has no `buildx`.
- The TypeScript types and the TOML schema are generated with the commands in `runfile.toml:27-46`.
- A **debug** build of Core overflows its stack in `CreateServer`. `RUST_MIN_STACK=33554432` avoids it. That code is not part of this work, and a release build was not tried.
- **Use a VM of your own for live tests.** Do not test on an Incus host or VM that other people use.
- The VM needs the [host setup](design.md#host-setup) first. Periphery shows on the Server what is missing.
