# Evidence

[Overview](../README.md)

Two researchers worked separately from one brief on 2026-12-17: Claude Opus 5.5 and Gemini 4 Neon (Antigravity). Their reports were then compared, and the points that decide the design were checked again in the source.

## Where they disagreed

| Topic | Positions | Result |
|---|---|---|
| Where the runtime setting lives | Opus: Stack. Neon: Server | Neither as proposed. The agent config gives one runtime per Server with fewer changes. See [design](../design.md#why-an-agent-setting) |
| How to stop an instance | Opus: CLI. Neon: REST | CLI. healthd restarts an instance that has no stop marker (`ic:cmd/ic-healthd/checker/instance.go:496`) |
| Container name in Komodo | Opus: `{project}-{instance}`. Neon: `{project}:{instance}` plus a service field | Docker-style name built from labels, plus Neon's service field. A colon fails Komodo's name check and its prefix matching |
| Does `config` output match Docker's? | Opus: no, `$` is not escaped. Neon: byte-identical, from the docs | Opus is right. Reproduced on both versions |
| `run --rm -d` | Opus: removes the instance at once. Neon: refused | Refused, on both versions |
| Secrets for one-off runs | Opus: `-e` values. Neon: `-e` or an env file, without exposing them | Keep them off the command line. An override file is proposed, UNVERIFIED |
| Minimum Incus version | Opus: 7.5 or 7.0.2 LTS, from the docs. Neon: 7.2 or 7.0.1 LTS, from the code | Both are accurate. Use the documented minimum |
| Update checks | Opus: keep `docker buildx`, then pick the platform. Neon: a Rust registry client | Rust client. An Incus host may have no Docker |

## Checked again in the source or by running it

- Every flag marked **[RUN]** in [incus-compose.md](incus-compose.md), using the binaries Opus built, with the Incus socket set to a path that does not exist.
- The `$` problem, compared with Docker Compose on the same file.
- `down` hiding errors, project adoption, name changes, labels, `oci.digest` missing from v1.4.2.
- Lifecycle requests without files, service matching, the digest method and its cache key, the daily prune, the terminal name check.
- The 128 KB log buffer, in the Incus and liblxc sources.
- `reqwest` 0.13.5 `unix_socket`: needs only a Unix target. Neon had left this open.
- komodo#1551: open, with one user comment and no maintainer reply.

## What the experiments changed

| Before | After |
|---|---|
| Logs can be read on demand, up to 128 KB | Each read empties the buffer, so Periphery must collect logs. Both researchers missed this |
| `core.https_address` is enough for the sidecars | With `:8443` and the unix socket, each sidecar needs an address |
| Main can be used like a release | It needs explicit helper image versions |
| healthd, `down`, digest and label claims, from the source | Confirmed on Incus 7.7 |

Details: [experiment results](../open-questions.md#experiment-results).

## Not verified

- Your own stacks, stacks with many containers, OVN networks, and Incus clusters.
- Whether `oci.digest` equals the platform entry for every registry. It did for two Docker Hub images.
- Whether a `core.https_address` that names a host removes the sidecar setup.
- The log collector beyond a 30-second test.
- The credentials-helper design, and the override file for one-off runs.
- The minimum rights for a restricted certificate, and a loopback-only `core.https_address`.
- The `incus` client package for the Periphery container image.
- The list of unsupported compose features, which comes from the incus-compose docs.
- Other citations were taken from the two reports. Only their file and line range were checked.
