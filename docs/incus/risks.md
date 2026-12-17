# Risks and security

[Overview](README.md) · [Design](design.md) · [Open questions](open-questions.md)

## Risks

| Risk | Likelihood | Effect | Response |
|---|---|---|---|
| **incus-compose changes quickly.** v1.0.0 came out on 2026-07-10. Main is 105 commits past v1.4.2, and most commits come from one author | High | Flags or output change | Pin a version. Use few commands. Test against each supported version |
| **The fork drifts from upstream Komodo** | High | Merge work at each release | New files, small branches, offer the design upstream |
| **Digest mismatch** | Certain if ignored, for multi-platform images | Endless redeploys | Design rule 5. Keep auto-update off until tested |
| **`down` reports false success** | Medium | Instances left after a Stack is deleted | Design rule 3 |
| **A project Komodo did not create is changed** | Low | Your data is changed | Design rule 6. Never send `down --project` |
| **The agent is replaced by one without Incus support** | Low | It ignores the setting. If Docker is on that host, stacks deploy to Docker | Pin the agent version. Optional: Core remembers the last reported runtime and refuses a change |
| **Deploy killed halfway.** `up -d` has no graceful cancel | Medium | The stack can be stopped or gone | Tell the user to deploy again. This worked in every test |
| **Log lines are lost.** Incus gives out each line once | High without a collector | Gaps in the log view | The [log collector](design.md#logs). Tell users not to run `incus-compose logs` on Komodo stacks |
| **A main build has no helper images of its own** | Certain | `up` uses wrong images or fails | Set the image versions, and test them with the pinned commit |
| **Files on disk changed since the deploy** | Medium | `stop` or `down` misses a removed service | Compare with the project's labels. Use `--remove-orphans` **[main]** |
| **Health depends on one sidecar** | Medium | No restarts while it is down | Show its state on the Server |
| **A `compose.incus.yaml` file is merged silently** | Low | Komodo's change detection does not see it | List it in the Stack's files |
| **Container files lost on restart** | Medium | Data loss for stacks moved from Docker without volumes | Migration note and a warning |
| **An Incus upgrade breaks incus-compose.** 7.7 needed three fixes | Medium | Deploys fail | Show both versions in the UI. Keep a support table. |

## Security

- **The Incus socket equals root on the host**, as the Docker socket does. Stack Write permission in Komodo is therefore equal to host root.
- **The `incus` group is not a safer choice.** It limits a user to one project, and this design needs one project per stack.
- **Restricted certificates are possible** but an administrator must create each project first. The minimum rights Periphery needs are UNVERIFIED.
- **`core.https_address` opens a network port.** Bind it to one address and firewall it. Whether a loopback-only address works with `ic-healthd` is UNVERIFIED.
- **The shared `ic-healthd` holds an unrestricted certificate.** Its own docs say a compromised daemon is a compromised Incus server (`ic:docs/root/healthd.md:458-467`). Project scope limits this, at the cost of one sidecar per stack.
- **Registry logins reach incusd inside the source URL**, which incusd logs at debug level (`ic:docs/root/compose-compatibility/differences.md:60-65`).
- **Keep secrets off the command line and out of logs.** Keep Komodo's masking, do not use `--debug`, and store the deploy record with mode 0600.
- **Check every name or ID** before it reaches `incus exec`, as Periphery already does for Docker.

## Worth reporting upstream

Nothing has been posted. With your agreement, these could be reported.

To Incus:

- Reading a console log empties it, and a full buffer is lost ([#4408](https://github.com/lxc/incus/issues/4408), closed by a bot). It must be filed through the web form.

To incus-compose:

- `config` does not escape `$`.
- `down` exits 0 after a failed delete.
- `logs` has no `--tail`, and it hides read errors (`ic:cmd/incus-compose/logs.go:290-298`).
- `up -d` does not handle cancellation.
- `up` has no option for the DNS sidecar's Incus address. The error names `INCUS_COMPOSE_DNS_INCUS`, which only `dns up` reads.
- The docs say the healthd address falls back to the bridge IP (`ic:docs/root/cli-reference/up-and-down.md:43`). Over the unix socket it fails instead.
