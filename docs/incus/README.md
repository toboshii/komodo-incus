# Incus stacks in Komodo

**Goal:** deploy and manage OCI container stacks on Incus from Komodo, using [lxc/incus-compose](https://github.com/lxc/incus-compose).

**Status:** research and [experiments](open-questions.md#experiment-results) finished 2026-12-17, on Incus 7.7. [Phase 1](plan.md#phase-1-deploy-and-see) was built and tested the same day: deploy, state, health, start, stop and destroy work.

## The answer

It is feasible. Komodo does two separate things with Docker, and each needs its own replacement:

| Komodo today | Replacement on Incus |
|---|---|
| Changes stacks with the `docker compose` CLI | The `incus-compose` CLI, with some flags translated |
| Reads state, health and stats from the Docker API and CLI | The Incus REST API, over the local socket |

**Recommended design:** make the runtime a setting of the Periphery agent (`container_runtime = "incus"`). One agent serves one runtime and appears in Komodo as one Server. The agent answers Core's existing requests with Docker-shaped data, so Core, the database and the UI change very little. Details: [design.md](design.md).

## What you will not get

- Logs from before Periphery started collecting them. Incus hands out each line only once, so Periphery must [collect and store logs itself](design.md#logs). Timestamps show when Periphery read the line.
- Docker Swarm, or Komodo Deployments (single `docker run` containers). A one-service Stack replaces a Deployment.
- `docker attach` behaviour. Exec terminals do work.
- Files written inside a container, outside a volume, after a restart. Incus resets them; Docker keeps them.

## Decisions made

Answered on 2026-12-17.

| # | Question | Decision |
|---|---|---|
| D1 | Do any hosts need Docker **and** Incus stacks? | No. The runtime is a setting of the agent |
| D2 | Which incus-compose version? | Main, pinned to one tested commit |
| D3 | May Periphery run on the Incus host, as a systemd service with full socket access? | Yes |
| D4 | Are `core.https_address` and the `ic-healthd` sidecar acceptable? | Yes |
| D5 | Is the 128 KB log view good enough? | Yes, but the experiments showed that Incus cannot provide it. See D11 |
| D6 | Should destroy keep the volumes and the empty Incus project? | Yes |
| D8 | Should Komodo take over stacks you already run with incus-compose? | No. It leaves them alone |
| D11 | Should Periphery collect and store logs itself? | Yes |

The smaller decisions are still open, in [open-questions.md](open-questions.md).

**Next step:** the rest of [phase 2](plan.md#phase-2-daily-operation). The log collector is done. How to build and test is in [plan.md](plan.md#working-on-this).

## Where to read more

| Read | When you want to |
|---|---|
| [design.md](design.md) | Understand the design, the rejected options and the traps |
| [plan.md](plan.md) | Start building: phases, files, types, tests |
| [open-questions.md](open-questions.md) | See the decisions and the experiment results |
| [risks.md](risks.md) | Judge risk, security and maintenance cost |
| [reference/feature-gap.md](reference/feature-gap.md) | Check whether one Komodo feature will work |
| [reference/incus-compose.md](reference/incus-compose.md) | Look up a flag, a name, a label or an Incus behaviour |
| [reference/komodo-touchpoints.md](reference/komodo-touchpoints.md) | Find the Komodo code that assumes Docker |
| [reference/evidence.md](reference/evidence.md) | See what was verified, what was not, and where the researchers disagreed |

## Conventions in these pages

- Komodo paths are relative to this repository at v2.4.0 (`92fd75ded`).
- `ic:` paths are relative to `lxc/incus-compose` at `19cc65a` (105 commits after v1.4.2).
- **[main]** marks incus-compose behaviour that is not in the v1.4.2 release.
- **UNVERIFIED** marks a claim nobody has checked.
