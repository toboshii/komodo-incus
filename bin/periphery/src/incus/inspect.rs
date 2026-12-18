//! Maps an Incus instance from a Komodo-managed project to Komodo's
//! Docker-shaped [Container] inspect response.
//!
//! Fields Incus cannot supply (such as Docker filesystem paths,
//! restart counters, exit codes, and healthcheck probe logs) are left
//! unset (`None` or empty) rather than filled with made-up values.

use std::collections::{BTreeMap, HashMap};

use anyhow::anyhow;
use komodo_client::entities::docker::{
  ContainerConfig, HealthConfig, PortBinding,
  container::{
    Container, ContainerHealth, ContainerState,
    ContainerStateStatusEnum, EndpointSettings, HealthStatusEnum,
    HostConfig, MountPoint, NetworkSettings, PortTypeEnum,
    RestartPolicy, RestartPolicyNameEnum,
  },
};

use super::{
  client::{IncusClient, IncusInstance, IncusProject},
  lists::{
    container_name, convert_health, convert_ports, convert_state,
    is_helper, parse_timestamp, service_of,
  },
  record::{self, DeployRecord},
};

const HEALTH_TEST: &str = "user.healthcheck.test";
const HEALTH_INTERVAL: &str = "user.healthcheck.interval";
const HEALTH_TIMEOUT: &str = "user.healthcheck.timeout";
const HEALTH_RETRIES: &str = "user.healthcheck.retries";
const HEALTH_START_PERIOD: &str = "user.healthcheck.start_period";
const HEALTH_START_INTERVAL: &str = "user.healthcheck.start_interval";
const HEALTH_RESTART: &str = "user.healthcheck.restart";
const HEALTH_MAX_RETRIES: &str = "user.healthcheck.max_retries";
const IMAGE_ALIAS: &str = "user.image_alias";
const BASE_IMAGE: &str = "volatile.base_image";

/// Inspects a single container by its Komodo name (`{project}-{service}-{n}`
/// or `container_name`) or its Incus UUID (`volatile.uuid`).
///
/// Fails closed if the container is not in a project with a matching
/// deploy record, if it is a helper/sidecar/temporary/one-off instance,
/// or if the name matches more than one container.
pub async fn inspect_container(
  name_or_id: &str,
) -> anyhow::Result<Container> {
  inspect_container_with(name_or_id, record::all, IncusClient::new)
    .await
}

async fn inspect_container_with(
  name_or_id: &str,
  load_records: impl FnOnce() -> anyhow::Result<Vec<DeployRecord>>,
  make_client: impl FnOnce() -> anyhow::Result<IncusClient>,
) -> anyhow::Result<Container> {
  let records = load_records()?;
  let client = make_client()?;
  let (instances, projects) =
    tokio::try_join!(client.all_instances(), client.projects())?;
  resolve_and_convert(name_or_id, &records, &projects, &instances)
}

fn resolve_and_convert(
  name_or_id: &str,
  records: &[DeployRecord],
  projects: &[IncusProject],
  instances: &[IncusInstance],
) -> anyhow::Result<Container> {
  if name_or_id.trim().is_empty() {
    return Err(anyhow!("Container name or ID is required"));
  }
  let own = records
    .iter()
    .filter(|record| projects.iter().any(|p| record.owns(p)))
    .map(|record| (record.incus_project.as_str(), record))
    .collect::<HashMap<_, _>>();

  let mut matches = Vec::new();
  for instance in instances {
    let Some(record) = own.get(instance.project.as_str()) else {
      continue;
    };
    if is_helper(instance) {
      continue;
    }
    let name = container_name(
      &record.project,
      service_of(instance),
      &instance.name,
    );
    let uuid = instance_uuid(instance);
    if name == name_or_id || uuid == Some(name_or_id) {
      matches.push((*record, instance, name));
    }
  }

  match matches.len() {
    0 => Err(anyhow!(
      "Incus container '{name_or_id}' was not found in any Komodo-managed project"
    )),
    1 => {
      let (record, instance, name) = matches.pop().unwrap();
      Ok(convert_instance(record, instance, name))
    }
    count => Err(anyhow!(
      "Incus container name '{name_or_id}' matches {count} containers across projects; specify the container ID (UUID) instead"
    )),
  }
}

fn instance_uuid(instance: &IncusInstance) -> Option<&str> {
  instance
    .config
    .get("volatile.uuid")
    .or_else(|| instance.expanded_config.get("volatile.uuid"))
    .map(String::as_str)
    .filter(|s| !s.is_empty())
}

fn effective_config(
  instance: &IncusInstance,
) -> HashMap<String, String> {
  let mut config = instance.expanded_config.clone();
  for (key, value) in &instance.config {
    config.insert(key.clone(), value.clone());
  }
  config
}

fn convert_instance(
  record: &DeployRecord,
  instance: &IncusInstance,
  name: String,
) -> Container {
  let config = effective_config(instance);
  let state_enum = convert_state(instance.status_code);
  let (path, args) = parse_entrypoint(&config);
  let (port_bindings, exposed_ports) = convert_port_bindings(
    &record.project,
    &instance.name,
    &instance.expanded_devices,
  );
  let mounts = convert_mounts(&instance.expanded_devices);
  let binds = convert_binds(&mounts);
  let (networks, primary_network) = convert_networks(
    &config,
    &instance.expanded_devices,
    instance.state.as_ref(),
  );

  Container {
    id: non_empty(&config, "volatile.uuid"),
    created: valid_timestamp(&instance.created_at),
    path,
    args,
    state: convert_container_state(instance, &config, state_enum),
    image: non_empty(&config, BASE_IMAGE),
    name: Some(name),
    host_config: Some(HostConfig {
      memory: config
        .get("limits.memory")
        .and_then(|v| parse_memory_bytes(v)),
      pids_limit: config
        .get("limits.processes")
        .and_then(|v| parse_positive_i64(v)),
      binds,
      network_mode: primary_network,
      port_bindings: port_bindings.clone(),
      restart_policy: convert_restart_policy(&config),
      privileged: config
        .get("security.privileged")
        .and_then(|v| parse_incus_bool(v)),
      ..Default::default()
    }),
    mounts,
    config: Some(ContainerConfig {
      hostname: (!instance.name.is_empty())
        .then(|| instance.name.clone()),
      user: convert_user(&config),
      exposed_ports,
      env: convert_env(&config),
      healthcheck: convert_healthcheck_config(&config),
      image: non_empty(&config, IMAGE_ALIAS),
      working_dir: non_empty(&config, "oci.cwd"),
      labels: convert_labels(&config),
      ..Default::default()
    }),
    network_settings: Some(NetworkSettings {
      ports: port_bindings,
      networks,
      ..Default::default()
    }),
    ..Default::default()
  }
}

fn convert_container_state(
  instance: &IncusInstance,
  config: &HashMap<String, String>,
  status: ContainerStateStatusEnum,
) -> Option<ContainerState> {
  if status == ContainerStateStatusEnum::Empty {
    return None;
  }

  let running = Some(matches!(
    status,
    ContainerStateStatusEnum::Running
      | ContainerStateStatusEnum::Paused
  ));
  let paused = Some(status == ContainerStateStatusEnum::Paused);
  let restarting =
    Some(status == ContainerStateStatusEnum::Restarting);
  let dead = Some(status == ContainerStateStatusEnum::Dead);

  let pid = instance
    .state
    .as_ref()
    .map(|s| s.pid)
    .filter(|&pid| pid > 0);

  let started_at = instance
    .state
    .as_ref()
    .and_then(|s| valid_timestamp(&s.started_at))
    .or_else(|| valid_timestamp(&instance.last_used_at));

  let has_active_check = parse_healthcheck_test(config)
    .is_some_and(|test| test.as_slice() != ["NONE"]);
  let health = (status == ContainerStateStatusEnum::Running
    && has_active_check)
    .then(|| convert_health(config))
    .filter(|s| {
      !matches!(s, HealthStatusEnum::Empty | HealthStatusEnum::None)
    })
    .map(|status| ContainerHealth {
      status,
      failing_streak: None,
      log: Vec::new(),
    });

  Some(ContainerState {
    status,
    running,
    paused,
    restarting,
    oom_killed: None,
    dead,
    pid,
    exit_code: None,
    error: None,
    started_at,
    finished_at: None,
    health,
  })
}

fn parse_entrypoint(
  config: &HashMap<String, String>,
) -> (Option<String>, Vec<String>) {
  let Some(raw) = non_empty(config, "oci.entrypoint") else {
    return (None, Vec::new());
  };
  let Some(parts) = shlex::split(&raw) else {
    return (None, Vec::new());
  };
  if parts.is_empty() {
    return (None, Vec::new());
  }
  let path = Some(parts[0].clone());
  let args = parts[1..].to_vec();
  (path, args)
}

fn convert_user(config: &HashMap<String, String>) -> Option<String> {
  let uid = non_empty(config, "oci.uid")?;
  match non_empty(config, "oci.gid") {
    Some(gid) => Some(format!("{uid}:{gid}")),
    None => Some(uid),
  }
}

fn convert_env(config: &HashMap<String, String>) -> Vec<String> {
  let mut env = config
    .iter()
    .filter_map(|(key, value)| {
      let var = key.strip_prefix("environment.")?;
      if var.is_empty() {
        return None;
      }
      Some(format!("{var}={value}"))
    })
    .collect::<Vec<_>>();
  env.sort();
  env
}

fn convert_labels(
  config: &HashMap<String, String>,
) -> HashMap<String, String> {
  config
    .iter()
    .filter_map(|(key, value)| {
      let label = key.strip_prefix("user.label.")?;
      if label.is_empty() {
        return None;
      }
      Some((label.to_string(), value.clone()))
    })
    .collect()
}

fn parse_healthcheck_test(
  config: &HashMap<String, String>,
) -> Option<Vec<String>> {
  let raw_test = config.get(HEALTH_TEST)?;
  let test = serde_json::from_str::<Vec<String>>(raw_test).ok()?;
  (!test.is_empty()).then_some(test)
}

fn convert_healthcheck_config(
  config: &HashMap<String, String>,
) -> Option<HealthConfig> {
  let test = parse_healthcheck_test(config)?;
  Some(HealthConfig {
    test,
    interval: config
      .get(HEALTH_INTERVAL)
      .and_then(|v| parse_go_duration_nanos(v)),
    timeout: config
      .get(HEALTH_TIMEOUT)
      .and_then(|v| parse_go_duration_nanos(v)),
    retries: config
      .get(HEALTH_RETRIES)
      .and_then(|v| parse_positive_i64(v)),
    start_period: config
      .get(HEALTH_START_PERIOD)
      .and_then(|v| parse_go_duration_nanos(v)),
    start_interval: config
      .get(HEALTH_START_INTERVAL)
      .and_then(|v| parse_go_duration_nanos(v)),
  })
}

fn convert_restart_policy(
  config: &HashMap<String, String>,
) -> Option<RestartPolicy> {
  let raw = non_empty(config, HEALTH_RESTART)?;
  match raw.as_str() {
    "no" => Some(RestartPolicy {
      name: RestartPolicyNameEnum::No,
      maximum_retry_count: None,
    }),
    "always" => Some(RestartPolicy {
      name: RestartPolicyNameEnum::Always,
      maximum_retry_count: None,
    }),
    "unless-stopped" => Some(RestartPolicy {
      name: RestartPolicyNameEnum::UnlessStopped,
      maximum_retry_count: None,
    }),
    "on-failure" => Some(RestartPolicy {
      name: RestartPolicyNameEnum::OnFailure,
      maximum_retry_count: config
        .get(HEALTH_MAX_RETRIES)
        .and_then(|v| parse_positive_i64(v)),
    }),
    other => {
      let count = other.strip_prefix("on-failure:")?;
      let max_retries = parse_positive_i64(count)?;
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::OnFailure,
        maximum_retry_count: Some(max_retries),
      })
    }
  }
}

fn convert_port_bindings(
  project: &str,
  instance: &str,
  devices: &HashMap<String, HashMap<String, String>>,
) -> (HashMap<String, Vec<PortBinding>>, Vec<String>) {
  let ports = convert_ports(project, instance, devices);
  let mut bindings = BTreeMap::<String, Vec<PortBinding>>::new();
  for port in ports {
    let proto = match port.typ {
      PortTypeEnum::TCP => "tcp",
      PortTypeEnum::UDP => "udp",
      PortTypeEnum::SCTP => "sctp",
      PortTypeEnum::EMPTY => continue,
    };
    let Some(public_port) = port.public_port else {
      continue;
    };
    let key = format!("{}/{proto}", port.private_port);
    bindings.entry(key).or_default().push(PortBinding {
      host_ip: port.ip,
      host_port: Some(public_port.to_string()),
    });
  }
  let exposed = bindings.keys().cloned().collect::<Vec<_>>();
  (bindings.into_iter().collect(), exposed)
}

fn convert_mounts(
  devices: &HashMap<String, HashMap<String, String>>,
) -> Vec<MountPoint> {
  let mut mounts = devices
    .values()
    .filter(|device| {
      device.get("type").map(String::as_str) == Some("disk")
    })
    .filter_map(|device| {
      let path = non_empty(device, "path")?;
      if path == "/" {
        return None;
      }
      let pool = non_empty(device, "pool");
      let source = non_empty(device, "source");
      let (typ, name, driver) = if let Some(pool) = pool {
        (Some(String::from("volume")), source.clone(), Some(pool))
      } else if source.is_some() {
        (Some(String::from("bind")), None, None)
      } else {
        (None, None, None)
      };
      let rw = match device.get("readonly") {
        Some(raw) => parse_incus_bool(raw).map(|ro| !ro),
        None => Some(true),
      };
      Some(MountPoint {
        typ,
        name,
        source,
        destination: Some(path),
        driver,
        mode: None,
        rw,
        propagation: None,
      })
    })
    .collect::<Vec<_>>();
  mounts.sort_by(|a, b| {
    (&a.destination, &a.source, &a.name).cmp(&(
      &b.destination,
      &b.source,
      &b.name,
    ))
  });
  mounts
}

fn convert_binds(mounts: &[MountPoint]) -> Vec<String> {
  mounts
    .iter()
    .filter_map(|mount| {
      if mount.typ.as_deref() != Some("bind") {
        return None;
      }
      let source = mount.source.as_deref()?;
      let dest = mount.destination.as_deref()?;
      let suffix = match mount.rw {
        Some(false) => ":ro",
        _ => "",
      };
      Some(format!("{source}:{dest}{suffix}"))
    })
    .collect()
}

fn convert_networks(
  config: &HashMap<String, String>,
  devices: &HashMap<String, HashMap<String, String>>,
  state: Option<&super::client::IncusInstanceState>,
) -> (HashMap<String, EndpointSettings>, Option<String>) {
  let mut sorted_devices = devices.iter().collect::<Vec<_>>();
  sorted_devices.sort_by(|(a, _), (b, _)| a.cmp(b));

  let mut networks = HashMap::new();
  let mut primary = None;
  let mut first = None;

  for (dev_key, device) in sorted_devices {
    if device.get("type").map(String::as_str) != Some("nic") {
      continue;
    }
    let Some(network_name) = non_empty(device, "network") else {
      continue;
    };
    if first.is_none() {
      first = Some(network_name.clone());
    }
    if dev_key == "eth0" {
      primary = Some(network_name.clone());
    }
    let ifname = device
      .get("name")
      .map(String::as_str)
      .filter(|s| !s.is_empty())
      .unwrap_or(dev_key.as_str());
    let runtime = state.and_then(|s| s.network.get(ifname));

    let mac_address = runtime
      .map(|n| n.hwaddr.as_str())
      .filter(|s| !s.is_empty())
      .map(str::to_string)
      .or_else(|| non_empty(device, "hwaddr"))
      .or_else(|| {
        non_empty(config, &format!("volatile.{dev_key}.hwaddr"))
      });

    let (ip_address, ip_prefix_len) = runtime
      .and_then(|n| runtime_address(&n.addresses, "inet", 32))
      .unwrap_or_else(|| parse_cidr(device.get("ipv4.address"), 32));

    let (global_ipv6_address, global_ipv6_prefix_len) = runtime
      .and_then(|n| runtime_address(&n.addresses, "inet6", 128))
      .unwrap_or_else(|| parse_cidr(device.get("ipv6.address"), 128));

    networks.insert(
      network_name,
      EndpointSettings {
        mac_address,
        gateway: non_empty(device, "ipv4.gateway"),
        ip_address,
        ip_prefix_len,
        ipv6_gateway: non_empty(device, "ipv6.gateway"),
        global_ipv6_address,
        global_ipv6_prefix_len,
        ..Default::default()
      },
    );
  }

  (networks, primary.or(first))
}

fn runtime_address(
  addresses: &[super::client::IncusInstanceNetworkAddress],
  family: &str,
  max_prefix: i64,
) -> Option<(Option<String>, Option<i64>)> {
  let addr = addresses.iter().find(|a| {
    a.family == family && a.scope == "global" && !a.address.is_empty()
  })?;
  let prefix = addr
    .netmask
    .parse::<i64>()
    .ok()
    .filter(|&n| (0..=max_prefix).contains(&n));
  Some((Some(addr.address.clone()), prefix))
}

fn parse_cidr(
  raw: Option<&String>,
  max_prefix: i64,
) -> (Option<String>, Option<i64>) {
  let Some(raw) = raw.map(String::as_str).filter(|s| !s.is_empty())
  else {
    return (None, None);
  };
  match raw.split_once('/') {
    Some((ip, prefix)) => {
      if ip.is_empty() {
        return (None, None);
      }
      let prefix_len = prefix
        .parse::<i64>()
        .ok()
        .filter(|&n| (0..=max_prefix).contains(&n));
      (Some(ip.to_string()), prefix_len)
    }
    None => (Some(raw.to_string()), None),
  }
}

fn non_empty(
  map: &HashMap<String, String>,
  key: &str,
) -> Option<String> {
  map.get(key).filter(|v| !v.is_empty()).cloned()
}

fn valid_timestamp(ts: &str) -> Option<String> {
  parse_timestamp(ts)
    .filter(|&secs| secs > 0)
    .map(|_| ts.to_string())
}

fn parse_positive_i64(s: &str) -> Option<i64> {
  s.parse::<i64>().ok().filter(|&n| n > 0)
}

fn parse_incus_bool(s: &str) -> Option<bool> {
  match s.to_lowercase().as_str() {
    "true" | "1" | "yes" | "on" => Some(true),
    "false" | "0" | "no" | "off" => Some(false),
    _ => None,
  }
}

/// Parses a positive Go `time.Duration` string (e.g. `5s`, `1m30s`,
/// `500ms`, `1.5s`) into nanoseconds. Invalid, negative, zero, or
/// overflowing values return `None`.
fn parse_go_duration_nanos(s: &str) -> Option<i64> {
  if s.is_empty() {
    return None;
  }
  let mut rest = s;
  let mut total: u128 = 0;

  while !rest.is_empty() {
    let int_len =
      rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    let (int_str, after_int) = rest.split_at(int_len);

    let (frac_str, after_num) = if let Some(after_dot) =
      after_int.strip_prefix('.')
    {
      let frac_len =
        after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
      after_dot.split_at(frac_len)
    } else {
      ("", after_int)
    };

    if int_str.is_empty() && frac_str.is_empty() {
      return None;
    }

    let int_val: u128 = if int_str.is_empty() {
      0
    } else {
      int_str.parse().ok()?
    };

    let (unit_ns, after_unit): (u128, &str) =
      if let Some(r) = after_num.strip_prefix("ns") {
        (1, r)
      } else if let Some(r) = after_num
        .strip_prefix("us")
        .or_else(|| after_num.strip_prefix("µs"))
        .or_else(|| after_num.strip_prefix("μs"))
      {
        (1_000, r)
      } else if let Some(r) = after_num.strip_prefix("ms") {
        (1_000_000, r)
      } else if let Some(r) = after_num.strip_prefix('s') {
        (1_000_000_000, r)
      } else if let Some(r) = after_num.strip_prefix('m') {
        (60_000_000_000, r)
      } else if let Some(r) = after_num.strip_prefix('h') {
        (3_600_000_000_000, r)
      } else {
        return None;
      };

    let mut frac_num: u128 = 0;
    let mut frac_den: u128 = 1;
    for b in frac_str.bytes() {
      if frac_den < 1_000_000_000_000_000_000 {
        frac_num = frac_num * 10 + (b - b'0') as u128;
        frac_den *= 10;
      }
    }

    let whole_ns = int_val.checked_mul(unit_ns)?;
    let frac_ns = frac_num.checked_mul(unit_ns)? / frac_den;
    total = total.checked_add(whole_ns)?.checked_add(frac_ns)?;
    rest = after_unit;
  }

  if total == 0 {
    return None;
  }
  i64::try_from(total).ok()
}

/// Parses an Incus byte-size string (e.g. `512MiB`, `2GB`, `1048576`)
/// into bytes. Percentages (`50%`), zero, negative, or unknown units
/// return `None`.
fn parse_memory_bytes(s: &str) -> Option<i64> {
  if s.is_empty() {
    return None;
  }
  let digits_len =
    s.bytes().take_while(|b| b.is_ascii_digit()).count();
  if digits_len == 0 {
    return None;
  }
  let (digits, unit) = s.split_at(digits_len);
  let value: u128 = digits.parse().ok()?;
  let multiplier: u128 = match unit {
    "" | "B" | "b" => 1,
    "KiB" | "kib" => 1024,
    "MiB" | "mib" => 1024u128.pow(2),
    "GiB" | "gib" => 1024u128.pow(3),
    "TiB" | "tib" => 1024u128.pow(4),
    "PiB" | "pib" => 1024u128.pow(5),
    "KB" | "kB" | "kb" => 1000,
    "MB" | "mb" => 1000u128.pow(2),
    "GB" | "gb" => 1000u128.pow(3),
    "TB" | "tb" => 1000u128.pow(4),
    "PB" | "pb" => 1000u128.pow(5),
    _ => return None,
  };
  let bytes = value.checked_mul(multiplier)?;
  if bytes == 0 {
    return None;
  }
  i64::try_from(bytes).ok()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::incus::{
    client::{
      IncusInstanceNetwork, IncusInstanceNetworkAddress,
      IncusInstanceState,
    },
    record::tests::record,
  };

  fn fixture() -> (Vec<IncusInstance>, Vec<IncusProject>) {
    (
      serde_json::from_str(include_str!("fixtures/instances.json"))
        .unwrap(),
      serde_json::from_str(include_str!("fixtures/projects.json"))
        .unwrap(),
    )
  }

  fn mark_project(projects: &mut [IncusProject], name: &str) {
    let project =
      projects.iter_mut().find(|p| p.name == name).unwrap();
    project.config.insert(
      String::from("user.komodo.record"),
      format!("id-{name}"),
    );
  }

  #[test]
  fn inspects_container_from_owned_project_by_name_and_uuid() {
    let (instances, mut projects) = fixture();
    mark_project(&mut projects, "ktest");
    let records = [record("ktest")];

    let by_name = resolve_and_convert(
      "ktest-web-1",
      &records,
      &projects,
      &instances,
    )
    .unwrap();
    let by_uuid = resolve_and_convert(
      "30f8c9c4-56ca-4f05-8953-2266e7c23c0f",
      &records,
      &projects,
      &instances,
    )
    .unwrap();
    assert_eq!(by_name, by_uuid);

    assert_eq!(
      by_name.id.as_deref(),
      Some("30f8c9c4-56ca-4f05-8953-2266e7c23c0f")
    );
    assert_eq!(by_name.name.as_deref(), Some("ktest-web-1"));
    assert_eq!(
      by_name.created.as_deref(),
      Some("2026-12-17T07:38:39.683927431Z")
    );
    assert_eq!(
      by_name.image.as_deref(),
      Some(
        "f6af1cef7a85110b25fcf3b2d979d4401761032ba2f3bb221ae4a23a45b6af0f"
      )
    );

    let state = by_name.state.as_ref().unwrap();
    assert_eq!(state.status, ContainerStateStatusEnum::Running);
    assert_eq!(state.running, Some(true));
    assert_eq!(state.paused, Some(false));
    assert_eq!(state.restarting, Some(false));
    assert_eq!(state.dead, Some(false));
    assert_eq!(state.pid, None);
    assert_eq!(state.exit_code, None);
    assert_eq!(state.oom_killed, None);
    assert_eq!(state.started_at, None);
    assert_eq!(state.finished_at, None);
    let health = state.health.as_ref().unwrap();
    assert_eq!(health.status, HealthStatusEnum::Healthy);
    assert_eq!(health.failing_streak, None);
    assert!(health.log.is_empty());

    let cfg = by_name.config.as_ref().unwrap();
    assert_eq!(cfg.hostname.as_deref(), Some("web-1"));
    assert_eq!(
      cfg.image.as_deref(),
      Some("docker.io/library/nginx:alpine")
    );
    assert_eq!(
      cfg.labels.get("incus-compose.service").map(String::as_str),
      Some("web")
    );
    let hc = cfg.healthcheck.as_ref().unwrap();
    assert_eq!(
      hc.test,
      ["CMD", "wget", "-q", "--spider", "http://localhost"]
    );
    assert_eq!(hc.interval, Some(5_000_000_000));
    assert_eq!(hc.timeout, None);
    assert_eq!(hc.retries, None);

    let host = by_name.host_config.as_ref().unwrap();
    assert_eq!(host.network_mode.as_deref(), Some("ktest-default"));
    assert_eq!(
      host.restart_policy,
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::UnlessStopped,
        maximum_retry_count: None,
      })
    );
    assert_eq!(host.memory, None);
    assert_eq!(host.pids_limit, None);
    assert_eq!(host.privileged, None);

    // Root disk is excluded from mounts.
    assert!(by_name.mounts.is_empty());

    // Fields Incus cannot supply stay unset.
    assert_eq!(by_name.resolv_conf_path, None);
    assert_eq!(by_name.hostname_path, None);
    assert_eq!(by_name.hosts_path, None);
    assert_eq!(by_name.log_path, None);
    assert_eq!(by_name.restart_count, None);
    assert_eq!(by_name.driver, None);
    assert_eq!(by_name.platform, None);
    assert_eq!(by_name.graph_driver, None);
    assert_eq!(by_name.size_rw, None);
    assert_eq!(by_name.size_root_fs, None);
    assert!(by_name.exec_ids.is_empty());
  }

  #[test]
  fn refuses_empty_name_missing_unowned_helper_and_ambiguous() {
    let (mut instances, mut projects) = fixture();
    let records = [record("ktest")];

    // Empty / whitespace name fails closed.
    for bad in ["", "   "] {
      let e =
        resolve_and_convert(bad, &records, &projects, &instances)
          .unwrap_err();
      assert!(e.to_string().contains("required"), "{e}");
    }

    // Project exists in Incus without Komodo's mark -> not found.
    let e = resolve_and_convert(
      "ktest-web-1",
      &records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");

    // Mark ktest; instances in the unowned incus-compose project stay hidden.
    mark_project(&mut projects, "ktest");
    let e = resolve_and_convert(
      "incus-compose-ic-dns",
      &records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");

    // Helper instances (temp and sidecar) inside an owned project are hidden too.
    let mut temp = instances
      .iter()
      .find(|i| i.name == "tick-1")
      .unwrap()
      .clone();
    temp.name = String::from("tmp-1");
    temp.config.insert(
      String::from("user.incus-compose.temp"),
      String::from("true"),
    );
    temp.config.insert(
      String::from("volatile.uuid"),
      String::from("uuid-temp"),
    );
    instances.push(temp);
    let e = resolve_and_convert(
      "uuid-temp",
      &records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");

    let mut sidecar = instances
      .iter()
      .find(|i| i.name == "ic-dns")
      .unwrap()
      .clone();
    sidecar.project = String::from("ktest");
    sidecar.config.insert(
      String::from("volatile.uuid"),
      String::from("uuid-sidecar"),
    );
    instances.push(sidecar);
    let e = resolve_and_convert(
      "uuid-sidecar",
      &records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");

    // Nonexistent container in owned project.
    let e = resolve_and_convert(
      "ktest-missing-1",
      &records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");

    // Ambiguous container_name across two owned projects refuses and
    // asks for UUID; passing UUID succeeds.
    projects.push(IncusProject {
      name: String::from("other"),
      config: HashMap::from([(
        String::from("user.komodo.record"),
        String::from("id-other"),
      )]),
    });
    let mut dup1 = instances
      .iter()
      .find(|i| i.name == "web-1")
      .unwrap()
      .clone();
    dup1.name = String::from("shared");
    dup1
      .config
      .insert(String::from("volatile.uuid"), String::from("uuid-1"));
    let mut dup2 = dup1.clone();
    dup2.project = String::from("other");
    dup2
      .config
      .insert(String::from("volatile.uuid"), String::from("uuid-2"));
    instances.push(dup1);
    instances.push(dup2);
    let two_records = [record("ktest"), record("other")];

    let e = resolve_and_convert(
      "shared",
      &two_records,
      &projects,
      &instances,
    )
    .unwrap_err();
    assert!(e.to_string().contains("matches 2 containers"), "{e}");
    assert!(e.to_string().contains("UUID"), "{e}");

    let resolved = resolve_and_convert(
      "uuid-2",
      &two_records,
      &projects,
      &instances,
    )
    .unwrap();
    assert_eq!(resolved.id.as_deref(), Some("uuid-2"));
  }

  #[test]
  fn maps_full_oci_runtime_mounts_ports_and_networks() {
    let instance = IncusInstance {
      name: String::from("api-1"),
      project: String::from("app"),
      status: String::from("Running"),
      status_code: 103,
      created_at: String::from("2026-12-17T07:38:39Z"),
      last_used_at: String::from("2026-12-17T07:38:40Z"),
      expanded_config: HashMap::from([
        (String::from("oci.cwd"), String::from("/srv/app")),
        (String::from("environment.FROM_PROFILE"), String::from("1")),
        (String::from("environment.OVERRIDE"), String::from("old")),
      ]),
      config: HashMap::from([
        (
          String::from("volatile.uuid"),
          String::from("11111111-2222-3333-4444-555555555555"),
        ),
        (
          String::from("volatile.base_image"),
          String::from("abcdef123456"),
        ),
        (
          String::from("volatile.eth1.hwaddr"),
          String::from("00:16:3e:00:00:02"),
        ),
        (
          String::from("user.image_alias"),
          String::from("ghcr.io/org/api:1.2"),
        ),
        (
          String::from("user.label.incus-compose.service"),
          String::from("api"),
        ),
        (String::from("user.label.tier"), String::from("backend")),
        (String::from("user.label."), String::from("ignored")),
        (
          String::from("oci.entrypoint"),
          String::from("/usr/local/bin/api --port '8080' --verbose"),
        ),
        (String::from("oci.uid"), String::from("1000")),
        (String::from("oci.gid"), String::from("1000")),
        (String::from("environment.OVERRIDE"), String::from("new")),
        (String::from("environment."), String::from("ignored")),
        (String::from("limits.memory"), String::from("512MiB")),
        (String::from("limits.processes"), String::from("256")),
        (String::from("security.privileged"), String::from("true")),
        (
          String::from("user.healthcheck.test"),
          String::from(
            r#"["CMD-SHELL","curl -f http://localhost:8080/health"]"#,
          ),
        ),
        (
          String::from("user.healthcheck.interval"),
          String::from("1m30s"),
        ),
        (
          String::from("user.healthcheck.timeout"),
          String::from("500ms"),
        ),
        (String::from("user.healthcheck.retries"), String::from("5")),
        (
          String::from("user.healthcheck.start_period"),
          String::from("10s"),
        ),
        (
          String::from("user.healthcheck.start_interval"),
          String::from("2s"),
        ),
        (
          String::from("user.healthcheck.status"),
          String::from("unhealthy"),
        ),
        (
          String::from("user.healthcheck.restart"),
          String::from("on-failure:3"),
        ),
      ]),
      expanded_devices: HashMap::from([
        (
          String::from("root"),
          HashMap::from([
            (String::from("type"), String::from("disk")),
            (String::from("path"), String::from("/")),
            (String::from("pool"), String::from("default")),
          ]),
        ),
        (
          String::from("data"),
          HashMap::from([
            (String::from("type"), String::from("disk")),
            (String::from("path"), String::from("/data")),
            (String::from("pool"), String::from("fast")),
            (String::from("source"), String::from("vol-app-data")),
          ]),
        ),
        (
          String::from("cfg"),
          HashMap::from([
            (String::from("type"), String::from("disk")),
            (String::from("path"), String::from("/etc/app.conf")),
            (String::from("source"), String::from("/srv/app.conf")),
            (String::from("readonly"), String::from("true")),
          ]),
        ),
        (
          String::from("port8080"),
          HashMap::from([
            (String::from("type"), String::from("proxy")),
            (
              String::from("listen"),
              String::from("tcp:0.0.0.0:8080"),
            ),
            (
              String::from("connect"),
              String::from("tcp:127.0.0.1:80"),
            ),
          ]),
        ),
        (
          String::from("eth0"),
          HashMap::from([
            (String::from("type"), String::from("nic")),
            (String::from("name"), String::from("eth0")),
            (String::from("network"), String::from("app-default")),
            (String::from("ipv4.gateway"), String::from("10.0.0.1")),
            (String::from("ipv6.gateway"), String::from("fd00::1")),
          ]),
        ),
        (
          String::from("eth1"),
          HashMap::from([
            (String::from("type"), String::from("nic")),
            (String::from("network"), String::from("app-internal")),
            (
              String::from("ipv4.address"),
              String::from("10.1.0.5/24"),
            ),
            (
              String::from("ipv6.address"),
              String::from("fd01::5/64"),
            ),
          ]),
        ),
      ]),
      state: Some(IncusInstanceState {
        pid: 4242,
        started_at: String::from("2026-12-17T07:39:00Z"),
        network: HashMap::from([(
          String::from("eth0"),
          IncusInstanceNetwork {
            hwaddr: String::from("00:16:3e:aa:bb:cc"),
            addresses: vec![
              IncusInstanceNetworkAddress {
                family: String::from("inet"),
                address: String::from("10.0.0.10"),
                netmask: String::from("24"),
                scope: String::from("global"),
              },
              IncusInstanceNetworkAddress {
                family: String::from("inet6"),
                address: String::from("fe80::1"),
                netmask: String::from("64"),
                scope: String::from("link"),
              },
              IncusInstanceNetworkAddress {
                family: String::from("inet6"),
                address: String::from("fd00::10"),
                netmask: String::from("64"),
                scope: String::from("global"),
              },
            ],
          },
        )]),
      }),
    };

    let c = convert_instance(
      &record("app"),
      &instance,
      String::from("app-api-1"),
    );

    assert_eq!(c.path.as_deref(), Some("/usr/local/bin/api"));
    assert_eq!(c.args, ["--port", "8080", "--verbose"]);

    let state = c.state.as_ref().unwrap();
    assert_eq!(state.pid, Some(4242));
    assert_eq!(
      state.started_at.as_deref(),
      Some("2026-12-17T07:39:00Z")
    );
    assert_eq!(
      state.health.as_ref().unwrap().status,
      HealthStatusEnum::Unhealthy
    );

    let cfg = c.config.as_ref().unwrap();
    assert_eq!(cfg.user.as_deref(), Some("1000:1000"));
    assert_eq!(cfg.working_dir.as_deref(), Some("/srv/app"));
    assert!(cfg.entrypoint.is_empty());
    assert!(cfg.cmd.is_empty());
    assert_eq!(cfg.env, ["FROM_PROFILE=1", "OVERRIDE=new"]);
    assert_eq!(cfg.exposed_ports, ["80/tcp"]);
    assert_eq!(
      cfg.labels.get("tier").map(String::as_str),
      Some("backend")
    );
    assert!(!cfg.labels.contains_key(""));

    let hc = cfg.healthcheck.as_ref().unwrap();
    assert_eq!(hc.interval, Some(90_000_000_000));
    assert_eq!(hc.timeout, Some(500_000_000));
    assert_eq!(hc.retries, Some(5));
    assert_eq!(hc.start_period, Some(10_000_000_000));
    assert_eq!(hc.start_interval, Some(2_000_000_000));

    let host = c.host_config.as_ref().unwrap();
    assert_eq!(host.memory, Some(512 * 1024 * 1024));
    assert_eq!(host.pids_limit, Some(256));
    assert_eq!(host.privileged, Some(true));
    assert_eq!(host.network_mode.as_deref(), Some("app-default"));
    assert_eq!(host.binds, ["/srv/app.conf:/etc/app.conf:ro"]);
    assert_eq!(
      host.restart_policy,
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::OnFailure,
        maximum_retry_count: Some(3),
      })
    );
    assert_eq!(
      host.port_bindings.get("80/tcp").unwrap(),
      &vec![PortBinding {
        host_ip: Some(String::from("0.0.0.0")),
        host_port: Some(String::from("8080")),
      }]
    );

    assert_eq!(c.mounts.len(), 2);
    assert_eq!(c.mounts[0].destination.as_deref(), Some("/data"));
    assert_eq!(c.mounts[0].typ.as_deref(), Some("volume"));
    assert_eq!(c.mounts[0].name.as_deref(), Some("vol-app-data"));
    assert_eq!(c.mounts[0].driver.as_deref(), Some("fast"));
    assert_eq!(c.mounts[0].rw, Some(true));

    assert_eq!(
      c.mounts[1].destination.as_deref(),
      Some("/etc/app.conf")
    );
    assert_eq!(c.mounts[1].typ.as_deref(), Some("bind"));
    assert_eq!(c.mounts[1].name, None);
    assert_eq!(c.mounts[1].source.as_deref(), Some("/srv/app.conf"));
    assert_eq!(c.mounts[1].rw, Some(false));

    let nets = &c.network_settings.as_ref().unwrap().networks;
    let eth0 = nets.get("app-default").unwrap();
    assert_eq!(
      eth0.mac_address.as_deref(),
      Some("00:16:3e:aa:bb:cc")
    );
    assert_eq!(eth0.ip_address.as_deref(), Some("10.0.0.10"));
    assert_eq!(eth0.ip_prefix_len, Some(24));
    assert_eq!(eth0.gateway.as_deref(), Some("10.0.0.1"));
    assert_eq!(eth0.global_ipv6_address.as_deref(), Some("fd00::10"));
    assert_eq!(eth0.global_ipv6_prefix_len, Some(64));
    assert_eq!(eth0.ipv6_gateway.as_deref(), Some("fd00::1"));

    let eth1 = nets.get("app-internal").unwrap();
    assert_eq!(
      eth1.mac_address.as_deref(),
      Some("00:16:3e:00:00:02")
    );
    assert_eq!(eth1.ip_address.as_deref(), Some("10.1.0.5"));
    assert_eq!(eth1.ip_prefix_len, Some(24));
    assert_eq!(eth1.global_ipv6_address.as_deref(), Some("fd01::5"));
    assert_eq!(eth1.global_ipv6_prefix_len, Some(64));
  }

  #[test]
  fn unknown_and_invalid_values_stay_unset_never_zero_or_blank() {
    let instance = IncusInstance {
      name: String::from("bad-1"),
      project: String::from("app"),
      status: String::from("Future"),
      status_code: 999,
      created_at: String::from("0001-01-01T00:00:00Z"),
      last_used_at: String::from("not-a-timestamp"),
      config: HashMap::from([
        (String::from("volatile.uuid"), String::new()),
        (String::from("oci.entrypoint"), String::from("'unclosed")),
        (String::from("limits.memory"), String::from("50%")),
        (String::from("limits.processes"), String::from("-5")),
        (String::from("security.privileged"), String::from("maybe")),
        (
          String::from("user.healthcheck.test"),
          String::from("not json"),
        ),
        (
          String::from("user.healthcheck.interval"),
          String::from("0s"),
        ),
        (
          String::from("user.healthcheck.timeout"),
          String::from("-5s"),
        ),
        (
          String::from("user.healthcheck.retries"),
          String::from("abc"),
        ),
        (
          String::from("user.healthcheck.start_period"),
          String::from("10days"),
        ),
        (
          String::from("user.healthcheck.restart"),
          String::from("on-failure:bad"),
        ),
      ]),
      expanded_config: HashMap::new(),
      expanded_devices: HashMap::from([
        (
          String::from("weird-disk"),
          HashMap::from([
            (String::from("type"), String::from("disk")),
            (String::from("path"), String::from("/mnt/weird")),
            (String::from("readonly"), String::from("sometimes")),
          ]),
        ),
        (
          String::from("bad-nic"),
          HashMap::from([
            (String::from("type"), String::from("nic")),
            (String::from("network"), String::from("net0")),
            (
              String::from("ipv4.address"),
              String::from("10.0.0.2/99"),
            ),
            (String::from("ipv6.address"), String::from("/64")),
          ]),
        ),
      ]),
      state: Some(IncusInstanceState {
        pid: 0,
        started_at: String::from("0001-01-01T00:00:00Z"),
        network: HashMap::new(),
      }),
    };

    let c = convert_instance(
      &record("app"),
      &instance,
      String::from("app-bad-1"),
    );
    assert_eq!(c.id, None);
    assert_eq!(c.created, None);
    assert_eq!(c.path, None);
    assert!(c.args.is_empty());

    assert_eq!(c.state, None);

    let cfg = c.config.as_ref().unwrap();
    assert!(cfg.entrypoint.is_empty());
    assert!(cfg.cmd.is_empty());
    assert_eq!(cfg.healthcheck, None);

    let host = c.host_config.as_ref().unwrap();
    assert_eq!(host.memory, None);
    assert_eq!(host.pids_limit, None);
    assert_eq!(host.privileged, None);
    assert_eq!(host.restart_policy, None);

    assert_eq!(c.mounts.len(), 1);
    assert_eq!(c.mounts[0].typ, None);
    assert_eq!(c.mounts[0].rw, None);

    let net = c
      .network_settings
      .as_ref()
      .unwrap()
      .networks
      .get("net0")
      .unwrap();
    assert_eq!(net.ip_address.as_deref(), Some("10.0.0.2"));
    assert_eq!(net.ip_prefix_len, None);
    assert_eq!(net.global_ipv6_address, None);
    assert_eq!(net.global_ipv6_prefix_len, None);
  }

  #[test]
  fn paused_restarting_dead_and_stopped_states_map_correctly() {
    let base = IncusInstance {
      name: String::from("s-1"),
      project: String::from("app"),
      status: String::new(),
      status_code: 102,
      last_used_at: String::from("2026-12-17T08:00:00Z"),
      ..Default::default()
    };

    // Stopped (102) -> Exited, started_at falls back to last_used_at.
    let c = convert_instance(
      &record("app"),
      &base,
      String::from("app-s-1"),
    );
    let s = c.state.unwrap();
    assert_eq!(s.status, ContainerStateStatusEnum::Exited);
    assert_eq!(s.running, Some(false));
    assert_eq!(s.paused, Some(false));
    assert_eq!(s.restarting, Some(false));
    assert_eq!(s.dead, Some(false));
    assert_eq!(s.started_at.as_deref(), Some("2026-12-17T08:00:00Z"));
    assert_eq!(s.health, None);

    // Paused (110) -> Running = true, Paused = true (Docker semantics).
    let mut paused = base.clone();
    paused.status_code = 110;
    let s = convert_instance(
      &record("app"),
      &paused,
      String::from("app-s-1"),
    )
    .state
    .unwrap();
    assert_eq!(s.status, ContainerStateStatusEnum::Paused);
    assert_eq!(s.running, Some(true));
    assert_eq!(s.paused, Some(true));

    // Starting (106) -> Restarting.
    let mut starting = base.clone();
    starting.status_code = 106;
    let s = convert_instance(
      &record("app"),
      &starting,
      String::from("app-s-1"),
    )
    .state
    .unwrap();
    assert_eq!(s.status, ContainerStateStatusEnum::Restarting);
    assert_eq!(s.restarting, Some(true));
    assert_eq!(s.running, Some(false));

    // Error (112) -> Dead.
    let mut dead = base;
    dead.status_code = 112;
    let s = convert_instance(
      &record("app"),
      &dead,
      String::from("app-s-1"),
    )
    .state
    .unwrap();
    assert_eq!(s.status, ContainerStateStatusEnum::Dead);
    assert_eq!(s.dead, Some(true));
    assert_eq!(s.running, Some(false));
  }

  #[test]
  fn parses_go_durations_memory_sizes_and_restart_policies() {
    assert_eq!(parse_go_duration_nanos("50ns"), Some(50));
    assert_eq!(parse_go_duration_nanos("10us"), Some(10_000));
    assert_eq!(parse_go_duration_nanos("10µs"), Some(10_000));
    assert_eq!(parse_go_duration_nanos("250ms"), Some(250_000_000));
    assert_eq!(parse_go_duration_nanos("1.5s"), Some(1_500_000_000));
    assert_eq!(parse_go_duration_nanos(".5s"), Some(500_000_000));
    assert_eq!(
      parse_go_duration_nanos("1h2m3s"),
      Some(3_723_000_000_000)
    );
    for bad in ["", "0s", "-1s", "5", "5d", "abc", ".", ".s"] {
      assert_eq!(parse_go_duration_nanos(bad), None, "{bad:?}");
    }

    assert_eq!(parse_memory_bytes("1024"), Some(1024));
    assert_eq!(parse_memory_bytes("1024B"), Some(1024));
    assert_eq!(parse_memory_bytes("4KiB"), Some(4 * 1024));
    assert_eq!(parse_memory_bytes("2MiB"), Some(2 * 1024 * 1024));
    assert_eq!(parse_memory_bytes("1GiB"), Some(1024 * 1024 * 1024));
    assert_eq!(parse_memory_bytes("1KB"), Some(1000));
    assert_eq!(parse_memory_bytes("1MB"), Some(1_000_000));
    assert_eq!(parse_memory_bytes("1GB"), Some(1_000_000_000));
    for bad in ["", "0", "0MiB", "50%", "-10MiB", "10XB", "MiB"] {
      assert_eq!(parse_memory_bytes(bad), None, "{bad:?}");
    }

    let policy = |entries: &[(&str, &str)]| {
      let map = entries
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
      convert_restart_policy(&map)
    };
    assert_eq!(
      policy(&[(HEALTH_RESTART, "no")]),
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::No,
        maximum_retry_count: None,
      })
    );
    assert_eq!(
      policy(&[(HEALTH_RESTART, "always")]),
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::Always,
        maximum_retry_count: None,
      })
    );
    assert_eq!(
      policy(&[
        (HEALTH_RESTART, "on-failure"),
        (HEALTH_MAX_RETRIES, "4"),
      ]),
      Some(RestartPolicy {
        name: RestartPolicyNameEnum::OnFailure,
        maximum_retry_count: Some(4),
      })
    );
    assert_eq!(policy(&[(HEALTH_RESTART, "unknown")]), None);
    assert_eq!(policy(&[(HEALTH_RESTART, "on-failure:-1")]), None);
  }

  #[test]
  fn covers_uuid_expanded_fallback_uid_only_udp_eth0_priority_and_false_bools()
   {
    let instance = IncusInstance {
      name: String::from("dns-1"),
      project: String::from("app"),
      status: String::from("Running"),
      status_code: 103,
      expanded_config: HashMap::from([(
        String::from("volatile.uuid"),
        String::from("expanded-only-uuid"),
      )]),
      config: HashMap::from([
        (
          String::from("user.label.incus-compose.service"),
          String::from("dns"),
        ),
        (String::from("oci.uid"), String::from("1001")),
        (String::from("security.privileged"), String::from("false")),
      ]),
      expanded_devices: HashMap::from([
        (
          String::from("a-mgmt"),
          HashMap::from([
            (String::from("type"), String::from("nic")),
            (String::from("network"), String::from("mgmt-net")),
          ]),
        ),
        (
          String::from("eth0"),
          HashMap::from([
            (String::from("type"), String::from("nic")),
            (String::from("network"), String::from("primary-net")),
          ]),
        ),
        (
          String::from("dns-udp"),
          HashMap::from([
            (String::from("type"), String::from("proxy")),
            (
              String::from("listen"),
              String::from("udp:0.0.0.0:5353"),
            ),
            (
              String::from("connect"),
              String::from("udp:127.0.0.1:53"),
            ),
          ]),
        ),
        (
          String::from("rw-bind"),
          HashMap::from([
            (String::from("type"), String::from("disk")),
            (String::from("path"), String::from("/var/cache")),
            (String::from("source"), String::from("/srv/cache")),
            (String::from("readonly"), String::from("false")),
          ]),
        ),
      ]),
      ..Default::default()
    };
    let projects = [IncusProject {
      name: String::from("app"),
      config: HashMap::from([(
        String::from("user.komodo.record"),
        String::from("id-app"),
      )]),
    }];
    let records = [record("app")];

    // M06: UUID lookup falls back to expanded_config.
    let c = resolve_and_convert(
      "expanded-only-uuid",
      &records,
      &projects,
      &[instance],
    )
    .unwrap();
    assert_eq!(c.id.as_deref(), Some("expanded-only-uuid"));

    // M14: uid without gid formats as "<uid>".
    let cfg = c.config.as_ref().unwrap();
    assert_eq!(cfg.user.as_deref(), Some("1001"));

    // M18: UDP proxy maps to "<port>/udp".
    assert_eq!(cfg.exposed_ports, ["53/udp"]);
    let host = c.host_config.as_ref().unwrap();
    assert!(host.port_bindings.contains_key("53/udp"));

    // M23: eth0 takes priority over alphabetically earlier NICs.
    assert_eq!(host.network_mode.as_deref(), Some("primary-net"));

    // M26: explicit "false" booleans map to false (not true).
    assert_eq!(host.privileged, Some(false));
    assert_eq!(c.mounts.len(), 1);
    assert_eq!(c.mounts[0].rw, Some(true));
    assert_eq!(host.binds, ["/srv/cache:/var/cache"]);
  }

  fn test_dev(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
      .iter()
      .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
      .collect()
  }

  fn test_inst(
    status_code: u32,
    config: &[(&str, &str)],
    devices: Vec<(&str, HashMap<String, String>)>,
  ) -> IncusInstance {
    IncusInstance {
      name: String::from("web-1"),
      project: String::from("app"),
      status_code,
      config: test_dev(config),
      expanded_devices: devices
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
      ..Default::default()
    }
  }

  #[test]
  fn m1_unknown_state_and_unknown_health_are_unset_not_blank() {
    let unknown_state = test_inst(999, &[], vec![]);
    let c = convert_instance(
      &record("app"),
      &unknown_state,
      String::from("app-web-1"),
    );
    assert_eq!(c.state, None);

    let unknown_health = test_inst(
      103,
      &[
        (HEALTH_TEST, r#"["CMD","true"]"#),
        ("user.healthcheck.status", "unknown"),
      ],
      vec![],
    );
    let c = convert_instance(
      &record("app"),
      &unknown_health,
      String::from("app-web-1"),
    );
    assert_eq!(c.state.unwrap().health, None);
  }

  #[test]
  fn m2_oci_entrypoint_fills_path_and_args_leaving_config_entrypoint_and_cmd_empty()
   {
    let inst = test_inst(
      103,
      &[(
        "oci.entrypoint",
        "/docker-entrypoint.sh nginx -g 'daemon off;'",
      )],
      vec![],
    );
    let c = convert_instance(
      &record("app"),
      &inst,
      String::from("app-web-1"),
    );
    assert_eq!(c.path.as_deref(), Some("/docker-entrypoint.sh"));
    assert_eq!(c.args, ["nginx", "-g", "daemon off;"]);
    let cfg = c.config.unwrap();
    assert!(cfg.entrypoint.is_empty());
    assert!(cfg.cmd.is_empty());
  }

  #[test]
  fn m3_never_started_instance_with_epoch_last_used_has_no_started_at()
   {
    let mut inst = test_inst(102, &[], vec![]);
    inst.last_used_at = String::from("1970-01-01T00:00:00Z");
    inst.state = Some(IncusInstanceState {
      pid: 0,
      started_at: String::from("0001-01-01T00:00:00Z"),
      network: HashMap::new(),
    });
    let c = convert_instance(
      &record("app"),
      &inst,
      String::from("app-web-1"),
    );
    let state = c.state.unwrap();
    assert_eq!(state.started_at, None);
    assert_eq!(state.pid, None);
  }

  #[test]
  fn l1_stopped_container_with_healthcheck_reports_no_health_state() {
    let inst = test_inst(
      102,
      &[
        (HEALTH_TEST, r#"["CMD","true"]"#),
        ("user.healthcheck.status", "stopped"),
      ],
      vec![],
    );
    let c = convert_instance(
      &record("app"),
      &inst,
      String::from("app-web-1"),
    );
    assert_eq!(c.state.unwrap().health, None);
    assert_eq!(
      c.config.unwrap().healthcheck.unwrap().test,
      ["CMD", "true"]
    );
  }

  #[test]
  fn l2_restart_only_none_healthcheck_reports_no_health_state() {
    let inst = test_inst(
      103,
      &[
        (HEALTH_TEST, r#"["NONE"]"#),
        ("user.healthcheck.status", "healthy"),
      ],
      vec![],
    );
    let c = convert_instance(
      &record("app"),
      &inst,
      String::from("app-web-1"),
    );
    assert_eq!(c.state.unwrap().health, None);
    assert_eq!(c.config.unwrap().healthcheck.unwrap().test, ["NONE"]);
  }

  #[test]
  fn l3_invalid_or_empty_healthcheck_test_is_unset() {
    for raw in ["CMD true", "not json", "[]"] {
      let inst = test_inst(
        103,
        &[(HEALTH_TEST, raw), ("user.healthcheck.status", "healthy")],
        vec![],
      );
      let c = convert_instance(
        &record("app"),
        &inst,
        String::from("app-web-1"),
      );
      assert_eq!(c.config.unwrap().healthcheck, None, "{raw:?}");
      assert_eq!(c.state.unwrap().health, None, "{raw:?}");
    }
  }

  #[test]
  fn l4_zero_retries_and_zero_processes_limit_are_unset() {
    let inst = test_inst(
      103,
      &[
        (HEALTH_TEST, r#"["CMD","true"]"#),
        (HEALTH_RETRIES, "0"),
        ("limits.processes", "0"),
      ],
      vec![],
    );
    let c = convert_instance(
      &record("app"),
      &inst,
      String::from("app-web-1"),
    );
    assert_eq!(c.config.unwrap().healthcheck.unwrap().retries, None);
    assert_eq!(c.host_config.unwrap().pids_limit, None);
  }

  #[test]
  fn m4_covers_ports_blank_entrypoint_env_sort_devices_nic_bools_durations_and_sizes()
   {
    // NetworkSettings.ports matches HostConfig.port_bindings.
    let c = convert_instance(
      &record("app"),
      &test_inst(
        103,
        &[],
        vec![(
          "p",
          test_dev(&[
            ("type", "proxy"),
            ("listen", "tcp:0.0.0.0:8080"),
            ("connect", "tcp:127.0.0.1:80"),
          ]),
        )],
      ),
      String::from("app-web-1"),
    );
    let ports = &c.network_settings.unwrap().ports;
    assert_eq!(ports, &c.host_config.unwrap().port_bindings);
    assert!(ports.contains_key("80/tcp"));

    // Whitespace-only oci.entrypoint is unset, not a panic.
    let c = convert_instance(
      &record("app"),
      &test_inst(103, &[("oci.entrypoint", "   ")], vec![]),
      String::from("app-web-1"),
    );
    assert_eq!(c.path, None);
    assert!(c.args.is_empty());
    let cfg = c.config.unwrap();
    assert!(cfg.entrypoint.is_empty());
    assert!(cfg.cmd.is_empty());

    // Env is deterministically sorted across many keys.
    let keys: Vec<(String, String)> = (0..30)
      .map(|n| (format!("environment.V{n:02}"), n.to_string()))
      .collect();
    let refs: Vec<(&str, &str)> =
      keys.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let env = convert_instance(
      &record("app"),
      &test_inst(103, &refs, vec![]),
      String::from("app-web-1"),
    )
    .config
    .unwrap()
    .env;
    let mut sorted = env.clone();
    sorted.sort();
    assert_eq!(env, sorted);

    // Unknown proxy protocol is skipped.
    let c = convert_instance(
      &record("app"),
      &test_inst(
        103,
        &[],
        vec![(
          "p",
          test_dev(&[
            ("type", "proxy"),
            ("listen", "sctp:0.0.0.0:9000"),
            ("connect", "sctp:127.0.0.1:9000"),
          ]),
        )],
      ),
      String::from("app-web-1"),
    );
    assert!(c.host_config.unwrap().port_bindings.is_empty());

    // Non-disk device with path is not a mount; non-nic with network is not a network.
    let c = convert_instance(
      &record("app"),
      &test_inst(
        103,
        &[],
        vec![
          (
            "fuse",
            test_dev(&[
              ("type", "unix-char"),
              ("path", "/dev/fuse"),
              ("source", "/dev/fuse"),
            ]),
          ),
          ("x", test_dev(&[("type", "proxy"), ("network", "netx")])),
        ],
      ),
      String::from("app-web-1"),
    );
    assert!(c.mounts.is_empty());
    assert!(c.network_settings.unwrap().networks.is_empty());

    // Runtime NIC lookup uses interface `name` over device key, and bounds prefix.
    let mut i = test_inst(
      103,
      &[],
      vec![(
        "eth0",
        test_dev(&[
          ("type", "nic"),
          ("network", "n"),
          ("name", "enp5s0"),
        ]),
      )],
    );
    i.state = Some(IncusInstanceState {
      network: HashMap::from([(
        String::from("enp5s0"),
        IncusInstanceNetwork {
          hwaddr: String::new(),
          addresses: vec![IncusInstanceNetworkAddress {
            family: String::from("inet"),
            address: String::from("10.9.9.9"),
            netmask: String::from("99"),
            scope: String::from("global"),
          }],
        },
      )]),
      ..Default::default()
    });
    let n = &convert_instance(
      &record("app"),
      &i,
      String::from("app-web-1"),
    )
    .network_settings
    .unwrap()
    .networks["n"];
    assert_eq!(n.ip_address.as_deref(), Some("10.9.9.9"));
    assert_eq!(n.ip_prefix_len, None);

    // Static IPv4 address without CIDR prefix keeps IP and leaves prefix None.
    let c = convert_instance(
      &record("app"),
      &test_inst(
        103,
        &[],
        vec![(
          "eth0",
          test_dev(&[
            ("type", "nic"),
            ("network", "n"),
            ("ipv4.address", "10.0.0.5"),
          ]),
        )],
      ),
      String::from("app-web-1"),
    );
    let n = &c.network_settings.unwrap().networks["n"];
    assert_eq!(n.ip_address.as_deref(), Some("10.0.0.5"));
    assert_eq!(n.ip_prefix_len, None);

    // Incus boolean spellings and case insensitivity.
    for t in ["TRUE", "1", "yes", "On"] {
      assert_eq!(parse_incus_bool(t), Some(true), "{t}");
    }
    for f in ["False", "0", "no", "OFF"] {
      assert_eq!(parse_incus_bool(f), Some(false), "{f}");
    }

    // Duration edge cases: trailing garbage, Greek mu, i64 overflow.
    assert_eq!(parse_go_duration_nanos("5ss"), None);
    assert_eq!(parse_go_duration_nanos("10μs"), Some(10_000));
    assert_eq!(parse_go_duration_nanos("3000000h"), None);

    // Memory units (TiB, TB, PiB, PB) and i64 overflow.
    assert_eq!(parse_memory_bytes("1TiB"), Some(1i64 << 40));
    assert_eq!(parse_memory_bytes("1TB"), Some(1_000_000_000_000));
    assert_eq!(parse_memory_bytes("1PiB"), Some(1i64 << 50));
    assert_eq!(
      parse_memory_bytes("1PB"),
      Some(1_000_000_000_000_000)
    );
    assert_eq!(parse_memory_bytes("9223372036854775808"), None);
  }

  #[tokio::test]
  async fn m4_propagates_record_and_client_setup_errors() {
    let err = inspect_container_with(
      "app-web-1",
      || Err(anyhow!("records dir unreadable")),
      || panic!("client should not be created after record error"),
    )
    .await
    .unwrap_err();
    assert!(
      err.to_string().contains("records dir unreadable"),
      "{err}"
    );

    let err = inspect_container_with(
      "app-web-1",
      || Ok(Vec::new()),
      || Err(anyhow!("incus client init failed")),
    )
    .await
    .unwrap_err();
    assert!(
      err.to_string().contains("incus client init failed"),
      "{err}"
    );
  }
}
