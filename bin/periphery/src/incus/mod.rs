//! Incus as the container runtime of this Periphery
//! (`container_runtime = "incus"`), see docs/incus/design.md.
//!
//! - Changes go through the `incus-compose` CLI ([compose]).
//! - Reads come from the Incus REST API ([client], [lists]).
//! - Only projects with a deploy record of this Periphery are read
//!   or changed ([record]).

use komodo_client::entities::{
  config::periphery::PeripheryConfig, server::ContainerRuntime,
};

use crate::{
  api::{PeripheryRequest, PeripheryRequestVariant},
  config::periphery_config,
};

pub mod compose;
pub mod host;
pub mod inspect;
pub mod lists;

mod client;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod live_proof;
mod record;

/// Periphery's config, or the one a test set ([fake::FakeIncus]).
fn config() -> &'static PeripheryConfig {
  #[cfg(test)]
  if let Some(config) = fake::config() {
    return config;
  }
  periphery_config()
}

/// Whether this Periphery manages Incus rather than Docker.
pub fn enabled() -> bool {
  config().container_runtime == ContainerRuntime::Incus
}

/// Refuses the requests which would reach for Docker. Checked for
/// every request, so it is a list of what works: a request added
/// later is refused until it is known to work with Incus.
pub fn check_supported(
  request: &PeripheryRequest,
) -> anyhow::Result<()> {
  if enabled() {
    check_supported_by_incus(request.into())
  } else {
    Ok(())
  }
}

fn check_supported_by_incus(
  request: PeripheryRequestVariant,
) -> anyhow::Result<()> {
  use PeripheryRequestVariant::*;
  let reason = match request {
    // About the host, the files on it, and Periphery itself.
    PollStatus
    | GetHealth
    | GetVersion
    | GetSystemProcesses
    | GetLatestCommit
    | ListGitProviders
    | ListImageRegistries
    | ListSecrets
    | CloneRepo
    | PullRepo
    | PullOrCloneRepo
    | RenameRepo
    | DeleteRepo
    | GetComposeContentsOnHost
    | WriteComposeContentsToHost
    | CancelDeploy
    | ListTerminals
    | CreateServerTerminal
    | DeleteTerminal
    | DeleteAllTerminals
    | ConnectTerminal
    | DisconnectTerminal
    | ExecuteTerminal
    | BeginPrivateKeyRotation
    | CommitPrivateKeyRotation
    | RotateCorePublicKey
    | PrepareCorePublicKeyRotation
    | CommitCorePublicKeyRotation
    | AbortCorePublicKeyRotation => return Ok(()),
    // These have an Incus branch.
    ComposePull | ComposeUp | ComposeExecution | ComposeRun
    | InspectContainer | PruneImages => {
      return Ok(());
    }
    GetComposeLog
    | GetComposeLogSearch
    | GetContainerLog
    | GetContainerLogSearch => {
      "Container logs are not supported yet on an Incus Server."
    }
    CreateContainerExecTerminal => {
      "Container terminals are not supported yet on an Incus Server."
    }
    GetLatestImageDigest => {
      "Image update checks are not supported yet on an Incus Server."
    }
    RunContainer => {
      "Deployments are not supported on an Incus Server. Use a Stack with one service."
    }
    _ => {
      return Err(anyhow::anyhow!(
        "{request:?} is not supported on an Incus Server."
      ));
    }
  };
  Err(anyhow::anyhow!(reason))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn docker_only_requests_are_refused() {
    use PeripheryRequestVariant::*;
    for request in [
      PollStatus,
      ComposeUp,
      ComposeExecution,
      ComposePull,
      ComposeRun,
      CancelDeploy,
      InspectContainer,
      // Daily on every Server by default: does nothing.
      PruneImages,
    ] {
      check_supported_by_incus(request).unwrap();
    }
    for request in [
      RunContainer,
      StopContainer,
      StopAllContainers,
      RemoveContainer,
      PruneSystem,
      PruneVolumes,
      DeleteVolume,
      DeploySwarmStack,
      Build,
      GetLatestImageDigest,
      GetComposeLog,
      CreateContainerExecTerminal,
      CreateContainerAttachTerminal,
    ] {
      let e = check_supported_by_incus(request).unwrap_err();
      assert!(e.to_string().contains("Incus Server"), "{e}");
    }
  }

  #[test]
  fn a_refusal_says_what_is_missing() {
    use PeripheryRequestVariant::*;
    for (request, reason) in [
      (GetComposeLog, "Container logs are not supported yet"),
      (GetComposeLogSearch, "Container logs are not supported yet"),
      (GetContainerLog, "Container logs are not supported yet"),
      (
        GetContainerLogSearch,
        "Container logs are not supported yet",
      ),
      (
        CreateContainerExecTerminal,
        "Container terminals are not supported yet",
      ),
      (
        GetLatestImageDigest,
        "Image update checks are not supported yet",
      ),
      (RunContainer, "Use a Stack with one service"),
      (StopContainer, "StopContainer is not supported"),
    ] {
      let e = check_supported_by_incus(request).unwrap_err();
      assert!(e.to_string().contains(reason), "{e}");
    }
  }
}
