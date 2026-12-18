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

use super::{
  client::{IncusClient, IncusInstance, IncusServer},
  config,
};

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

/// The last check, and when it was done.
type LastCheck = Option<(Instant, HostCheck)>;

/// Adds the runtime and what the host is missing for it.
pub async fn add_information(info: &mut PeripheryInformation) {
  static LAST: Mutex<LastCheck> = Mutex::const_new(None);
  let check =
    recent_check(&mut *LAST.lock().await, Instant::now()).await;
  apply_check(info, check);
}

fn apply_check(info: &mut PeripheryInformation, check: HostCheck) {
  info.container_runtime = ContainerRuntime::Incus;
  // Not supported yet: the UI then doesn't offer them.
  info.container_terminals_disabled = true;
  info.docker_connected = check.connected;
  info.incus_version = check.incus_version;
  info.incus_compose_version = check.incus_compose_version;
  info.runtime_warnings = check.warnings;
}

async fn recent_check(
  last: &mut LastCheck,
  now: Instant,
) -> HostCheck {
  if let Some((at, check)) = last
    && now.duration_since(*at) < CHECK_VALID
  {
    return check.clone();
  }
  let check = check_host().await;
  for warning in new_warnings(last, &check) {
    warn!("Incus host check | {warning}");
  }
  *last = Some((now, check.clone()));
  check
}

/// What to log: nothing while the warnings stay the same.
fn new_warnings<'a>(
  last: &LastCheck,
  check: &'a HostCheck,
) -> &'a [String] {
  match last {
    Some((_, last)) if last.warnings == check.warnings => &[],
    _ => &check.warnings,
  }
}

async fn check_host() -> HostCheck {
  let mut check = HostCheck::default();
  match incus_compose_version().await {
    Ok(version) => check.incus_compose_version = version,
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
        &config().incus_sidecar_url,
        &config().incus_helper_version,
      ));
      check.incus_version = Some(server.environment.server_version)
        .filter(|version| !version.is_empty());
    }
    Err(e) => check.warnings.push(format!("{e:#}")),
  }
  check
}

/// The version of incus-compose, once it is known to have what
/// Periphery uses (which no release up to v1.4.2 has).
///
/// None when it prints no version: shown as unknown.
pub async fn incus_compose_version() -> anyhow::Result<Option<String>>
{
  let binary = &config().incus_compose_path;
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
  let version = version.trim();
  let version = version
    .strip_prefix("incus-compose version")
    .unwrap_or(version)
    .trim();
  Ok((!version.is_empty()).then(|| version.to_string()))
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
  use super::{
    super::{client::IncusEnvironment, fake::FakeIncus},
    *,
  };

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
      ..Default::default()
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
    let dns = sidecar("user.dns.scope", "global", "Stopped");
    let res = warnings("7.7", ":8443", &[dns], url);
    assert!(res.contains("DNS sidecar is stopped"), "{res}");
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

  #[tokio::test]
  async fn a_check_is_used_for_a_while() {
    let fake = FakeIncus::start("host-recent");
    let start = Instant::now();
    let mut last = None;
    let first = recent_check(&mut last, start).await;
    assert!(first.warnings.is_empty());

    fake.set("broken-GET-server", "");
    let almost = start + CHECK_VALID - Duration::from_secs(1);
    assert!(recent_check(&mut last, almost).await.connected);
    let after = start + CHECK_VALID;
    let broken = recent_check(&mut last, after).await;
    assert!(!broken.connected);

    // The same warnings are logged once, others again.
    assert!(new_warnings(&last, &broken).is_empty());
    assert_eq!(new_warnings(&None, &broken).len(), 1);
    let other = HostCheck {
      warnings: vec![String::from("other")],
      ..Default::default()
    };
    assert_eq!(new_warnings(&last, &other), ["other"]);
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

  #[tokio::test]
  async fn a_host_is_checked() {
    let fake = FakeIncus::start("host");
    let check = check_host().await;
    assert!(check.connected);
    assert_eq!(check.incus_version.unwrap(), "7.7");
    assert_eq!(check.incus_compose_version.unwrap(), "1.5.0");
    assert!(check.warnings.is_empty(), "{:?}", check.warnings);

    // Not told is unknown, not blank.
    fake.set("version", "");
    fake.set(
      "server.json",
      r#"{"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":""}}"#,
    );
    let check = check_host().await;
    assert!(check.connected);
    assert!(check.incus_version.is_none());
    assert!(check.incus_compose_version.is_none());

    fake.set("version", "1.6.0\n");
    assert_eq!(
      incus_compose_version().await.unwrap().unwrap(),
      "1.6.0"
    );

    // The sidecars are looked at.
    fake.project(GLOBAL_PROJECT, None);
    fake.instance(
      GLOBAL_PROJECT,
      "ic-healthd",
      serde_json::json!({ "user.healthcheck.daemon": "true" }),
    );
    let check = check_host().await;
    assert!(check.warnings.is_empty(), "{:?}", check.warnings);

    // Each failure is told, and the rest still is checked.
    fake.set("fail-version", "");
    let check = check_host().await;
    assert!(check.connected);
    assert!(check.incus_compose_version.is_none());
    assert_eq!(check.warnings.len(), 1);
    assert!(check.warnings[0].contains("broken version"));
    fake.unset("fail-version");
    for broken in ["broken-GET-server", "broken-GET-instances"] {
      fake.set(broken, "");
      let check = check_host().await;
      assert!(!check.connected);
      assert!(check.incus_version.is_none());
      assert!(check.incus_compose_version.is_some());
      assert_eq!(check.warnings.len(), 1);
      assert!(check.warnings[0].contains("it broke"));
      let mut info = PeripheryInformation {
        docker_connected: true,
        ..Default::default()
      };
      apply_check(&mut info, check);
      assert!(!info.docker_connected);
      assert_eq!(info.runtime_warnings.len(), 1);
      assert!(info.runtime_warnings[0].contains("it broke"));
      fake.unset(broken);
    }
  }
}
