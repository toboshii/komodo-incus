//! What incus-compose needs on the host: checked and reported on the
//! Server, never set up silently.

use std::{
  net::IpAddr,
  time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use command::{CommandOptions, run_standard_command};
use komodo_client::entities::server::{
  ContainerRuntime, PeripheryInformation,
};
use shell_escape::unix::escape;
use tokio::sync::Mutex;

use crate::config::periphery_config;

use super::client::{IncusClient, IncusInstance, IncusServer};

/// The Incus project of the shared sidecars.
const GLOBAL_PROJECT: &str = "incus-compose";

/// How long a host check is used for: the Server is polled every few
/// seconds.
const CHECK_VALID: Duration = Duration::from_secs(60);

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default)]
struct HostCheck {
  connected: bool,
  incus_version: Option<String>,
  incus_compose_version: Option<String>,
  warnings: Vec<String>,
}

/// Adds the runtime and what the host is missing for it.
pub async fn add_information(info: &mut PeripheryInformation) {
  static LAST: Mutex<Option<(Instant, HostCheck)>> =
    Mutex::const_new(None);
  let mut last = LAST.lock().await;
  let check = match &*last {
    Some((at, check)) if at.elapsed() < CHECK_VALID => check.clone(),
    _ => {
      let check = check_host().await;
      let changed = last
        .as_ref()
        .is_none_or(|(_, last)| last.warnings != check.warnings);
      if changed {
        for warning in &check.warnings {
          warn!("Incus host check | {warning}");
        }
      }
      *last = Some((Instant::now(), check.clone()));
      check
    }
  };
  info.container_runtime = ContainerRuntime::Incus;
  // Not supported yet: the UI then doesn't offer them.
  info.container_terminals_disabled = true;
  info.docker_connected = check.connected;
  info.incus_version = check.incus_version;
  info.incus_compose_version = check.incus_compose_version;
  info.runtime_warnings = check.warnings;
}

async fn check_host() -> HostCheck {
  let mut check = HostCheck::default();
  match incus_compose_version().await {
    Ok(version) => check.incus_compose_version = Some(version),
    Err(e) => check.warnings.push(format!("{e:#}")),
  }
  let incus = async {
    let client = IncusClient::new()?;
    let server = client.server().await?;
    // The project is missing until the first deploy.
    let sidecars = match client.project(GLOBAL_PROJECT).await? {
      Some(_) => client.instances(GLOBAL_PROJECT).await?,
      None => Vec::new(),
    };
    anyhow::Ok((server, sidecars))
  };
  match incus.await {
    Ok((server, sidecars)) => {
      check.connected = true;
      check.warnings.extend(host_warnings(
        &server,
        &sidecars,
        &periphery_config().incus_sidecar_url,
        &periphery_config().incus_helper_version,
      ));
      check.incus_version = Some(server.environment.server_version);
    }
    Err(e) => check.warnings.push(format!("{e:#}")),
  }
  check
}

/// The version of incus-compose, once it is known to have what
/// Periphery uses (which no release up to v1.4.2 has).
pub async fn incus_compose_version() -> anyhow::Result<String> {
  let binary = &periphery_config().incus_compose_path;
  let run = |args: &'static str| async move {
    let output = run_standard_command(
      &format!("{} {args}", escape(binary.into())),
      CommandOptions::default().timeout(COMMAND_TIMEOUT),
    )
    .await;
    if output.success() {
      Ok(output.stdout)
    } else {
      Err(anyhow!("{}", output.stderr.trim()))
        .with_context(|| format!("Failed to run '{binary} {args}'"))
    }
  };
  let (version, up_help) =
    tokio::try_join!(run("version"), run("up --help"))?;
  if !up_help.contains("--remove-orphans") {
    return Err(anyhow!(
      "This incus-compose is too old for Komodo: it has no 'up --remove-orphans'. Found: {}",
      version.trim()
    ));
  }
  Ok(
    version
      .trim()
      .trim_start_matches("incus-compose version ")
      .to_string(),
  )
}

/// A published incus-compose helper image.
pub fn helper_image(name: &str, version: &str) -> String {
  format!("ghcr.io/lxc/incus-compose/{name}:{version}")
}

fn host_warnings(
  server: &IncusServer,
  sidecars: &[IncusInstance],
  sidecar_url: &str,
  helper_version: &str,
) -> Vec<String> {
  let mut warnings = Vec::new();

  let version = &server.environment.server_version;
  if !supported_version(version) {
    warnings.push(format!(
      "Incus {version} is older than incus-compose supports: it needs 7.5, or 7.0.2 LTS."
    ));
  }

  let https_address = server
    .config
    .get("core.https_address")
    .and_then(|address| address.as_str())
    .unwrap_or_default();
  let names_host = address_names_host(https_address);
  if https_address.is_empty() {
    warnings.push(String::from(
      "Incus has no 'core.https_address' set. The image cache, health checks and restart policies of incus-compose need it.",
    ));
  } else if !names_host && sidecar_url.is_empty() {
    warnings.push(format!(
      "The Incus 'core.https_address' ({https_address}) names no host which containers can reach. Set 'incus_sidecar_url' in the Periphery config, eg. \"https://10.0.0.1:8443\"."
    ));
  }

  let sidecar = |is: fn(&IncusInstance) -> bool| {
    sidecars.iter().find(|instance| is(instance))
  };
  let healthd = sidecar(|instance| {
    instance
      .config
      .get("user.healthcheck.daemon")
      .is_some_and(|value| value == "true")
  });
  // The first deploy creates it.
  if let Some(healthd) = healthd
    && healthd.status != "Running"
  {
    warnings.push(format!(
      "The incus-compose health sidecar is {}: no health checks and restart policies. Run 'incus-compose healthd up'.",
      healthd.status.to_lowercase()
    ));
  }
  match sidecar(|instance| {
    instance.config.contains_key("user.dns.scope")
  }) {
    Some(dns) if dns.status != "Running" => warnings.push(format!(
      "The incus-compose DNS sidecar is {}. Run 'incus-compose dns up'.",
      dns.status.to_lowercase()
    )),
    // `up` creates it too, but can't be told its address.
    None if !https_address.is_empty() && !names_host => {
      let url = if sidecar_url.is_empty() {
        "https://HOST:8443"
      } else {
        sidecar_url
      };
      let image = if helper_version.is_empty() {
        String::new()
      } else {
        format!(
          "INCUS_COMPOSE_DNS_IMAGE={} ",
          helper_image("ic-dns", helper_version)
        )
      };
      warnings.push(format!(
        "The incus-compose DNS sidecar is missing, and deploys fail without it. Run '{image}incus-compose dns up --incus {url}' once on this host."
      ));
    }
    _ => {}
  }
  warnings
}

/// Whether incus-compose supports this version of Incus. One which
/// doesn't parse is given the benefit of the doubt.
fn supported_version(version: &str) -> bool {
  let mut numbers =
    version.split('.').map(|number| number.parse::<u32>().ok());
  let (Some(Some(major)), Some(Some(minor))) =
    (numbers.next(), numbers.next())
  else {
    return true;
  };
  let patch = numbers.next().flatten().unwrap_or_default();
  (major, minor) >= (7, 5) || (major, minor) == (7, 0) && patch >= 2
}

/// Whether `core.https_address` names a host a container can reach,
/// rather than only a port or every address.
fn address_names_host(address: &str) -> bool {
  let host = match address.rsplit_once(':') {
    Some((host, _)) => host.trim_matches(['[', ']']),
    None => address,
  };
  match host.parse::<IpAddr>() {
    Ok(ip) => !ip.is_unspecified() && !ip.is_loopback(),
    Err(_) => !host.is_empty(),
  }
}

#[cfg(test)]
mod tests {
  use super::{super::client::IncusEnvironment, *};

  fn warnings(
    version: &str,
    address: &str,
    sidecars: &[IncusInstance],
    url: &str,
  ) -> String {
    let server = IncusServer {
      config: [("core.https_address".to_string(), address.into())]
        .into(),
      environment: IncusEnvironment {
        server_version: version.to_string(),
      },
    };
    host_warnings(&server, sidecars, url, "1.4.2").join("\n")
  }

  fn sidecar(key: &str, value: &str, status: &str) -> IncusInstance {
    IncusInstance {
      status: status.to_string(),
      config: [(key.to_string(), value.to_string())].into(),
      ..Default::default()
    }
  }

  #[test]
  fn a_host_is_told_what_it_misses() {
    let url = "https://10.77.0.1:8443";
    assert_eq!(warnings("7.7", "10.77.0.1:8443", &[], ""), "");
    let dns = sidecar("user.dns.scope", "global", "Running");
    assert_eq!(warnings("7.7", ":8443", &[dns], url), "");

    let res = warnings("7.7", ":8443", &[], url);
    assert!(
      res.contains(
        "'INCUS_COMPOSE_DNS_IMAGE=ghcr.io/lxc/incus-compose/ic-dns:1.4.2 incus-compose dns up --incus https://10.77.0.1:8443'"
      ),
      "{res}"
    );
    let res = warnings("7.7", "[::]:8443", &[], "");
    assert!(res.contains("incus_sidecar_url"), "{res}");
    let res = warnings("7.7", "", &[], "");
    assert!(res.contains("no 'core.https_address'"), "{res}");
    let res = warnings("7.4", "10.77.0.1:8443", &[], "");
    assert!(res.contains("older than"), "{res}");
    let healthd =
      sidecar("user.healthcheck.daemon", "true", "Stopped");
    let res = warnings("7.7", "10.77.0.1:8443", &[healthd], "");
    assert!(res.contains("health sidecar is stopped"), "{res}");
  }

  #[test]
  fn incus_versions_compare() {
    for version in ["7.5", "7.7", "8.0", "7.0.2", "7.10", "dev"] {
      assert!(supported_version(version), "{version}");
    }
    for version in ["7.4", "7.0.1", "7.0", "6.23"] {
      assert!(!supported_version(version), "{version}");
    }
  }
}
