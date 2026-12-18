# Open questions

[Overview](README.md) · [Design](design.md) · [Plan](plan.md)

## Decided

Answered on 2026-12-17.

| # | Question | Decision | Result |
|---|---|---|---|
| D1 | Do any hosts need Docker **and** Incus stacks? | No | The runtime is a setting of the agent, one per Server |
| D2 | Pin a main build, or wait for the next release? | Main | Pin one commit. `ls`, `--remove-orphans`, `oci.digest` and the Incus 7.7 fixes are available. v1.4.2 is not supported. Research used `19cc65a` |
| D3 | May Periphery run on the Incus host under systemd, with full socket access? | Yes | No container image is needed at first. The socket is equal to root on the host |
| D4 | Are `core.https_address` and `ic-healthd` acceptable? | Yes | Image cache, health checks and restart policies work as incus-compose intends. Firewall the port. The sidecars need an explicit address, see [host setup](design.md#host-setup) |
| D5 | Is a 128 KB log view without timestamps enough? | Yes | Overtaken by experiment E2: Incus cannot provide this view on demand. D11 replaces it |
| D6 | Should destroy keep the volumes and the empty Incus project? | Yes | Destroy removes containers and networks only. Never use `down --project`, which deletes everything in the project, external volumes included |
| D8 | Should Komodo take over stacks you already run with incus-compose? | No | Komodo refuses to deploy into a project it did not create, and never changes one |
| D11 | Should Periphery collect and store logs itself? | Yes | Phase 2 builds the [log collector](design.md#logs) |

## Still open

| # | Question | Why it matters | Blocks | Suggested default |
|---|---|---|---|---|
| D12 | What may prune delete? | Destroy keeps volumes and empty projects (D6), so they pile up | Prune in phase 4 | Opt-in, and only in projects with a deploy record |
| D7 | Do you use private registries? Which? | Logins work differently from Docker | Phase 3 order | Public registries first. Until then, add private ones as Incus remotes by hand |
| D9 | Do you also want Deployments, system containers or VMs? | Much larger scope | Scope | No, compose stacks only |
| D10 | Share the design in komodo#1551? | Upstream support would end the fork's maintenance cost | Nothing | Yes, and keep building meanwhile |

## Experiment results

Run on 2026-12-17 in a Debian 13 VM with Incus 7.7 and LXC 7.0.0, over the unix socket. incus-compose was built from `19cc65a`. Everything created was removed afterwards.

| # | Question | Result |
|---|---|---|
| E1 | Does the stack run? | **Yes, after [host setup](design.md#host-setup).** Without it, `up` failed on the address of each sidecar. The REST API returned every label, state and health value the design uses |
| E2 | What do logs contain? | stdout and stderr, with no mark to tell them apart. **Reading removes the lines**, and a full buffer can fail and be lost. Polling every 2 seconds lost nothing |
| E3 | Does healthd undo a stop made outside incus-compose? | **Yes**, after about 20 seconds. `incus-compose stop` and `pause` held |
| E4 | Which digest is stored? | The platform digest, equal to the amd64 entry in the registry index. The index digest differs |
| E5 | What is left after a cancelled deploy? | Exit 143 at once. Instances were left running, stopped or removed, depending on the moment. The next `up` recovered each time |
| E6 | Does a failed `down` exit 0? | **Yes.** A protected instance and its network were left, with only a warning |
| E7 | How slow is the status poll? | About 30 ms for 4 containers. Not measured with many |

Also confirmed:

- `stop` without a compose file fails with exit 1. incus-compose also searches parent folders, so always pass `-f`.
- `down` leaves the containers of services that are no longer in the files, with no error. `--remove-orphans` removes them.

**v1.4.2 was not run.** D2 made that unnecessary.

<details>
<summary>Test stack</summary>

```yaml
name: ktest
services:
  web:
    image: docker.io/library/nginx:alpine
    restart: unless-stopped
    healthcheck: {test: ["CMD", "wget", "-q", "--spider", "http://localhost"], interval: 5s}
  tick:
    image: docker.io/library/busybox:1.37
    command: ["sh", "-c", "i=0; while true; do i=$$((i+1)); echo out-$$i; echo err-$$i >&2; sleep 0.01; done"]
```

</details>
