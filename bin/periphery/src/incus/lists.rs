//! The instances, projects and images of Komodo's Incus projects, as
//! the Docker lists Core reads the Stack states from.

use std::collections::{BTreeMap, HashMap, HashSet};

use komodo_client::entities::{
  docker::{
    DockerLists,
    container::{
      ContainerListItem, ContainerStateStatusEnum, HealthStatusEnum,
      Port, PortTypeEnum,
    },
    image::ImageListItem,
  },
  stack::ComposeProject,
};

use super::{
  client::{IncusClient, IncusImage, IncusInstance, IncusProject},
  record::{self, DeployRecord},
};

const SERVICE_LABEL: &str = "user.label.incus-compose.service";
const HEALTH_STATUS: &str = "user.healthcheck.status";
const HEALTH_TEST: &str = "user.healthcheck.test";
/// The image name as the compose file has it.
const IMAGE_ALIAS: &str = "user.image_alias";
/// The fingerprint of the image an instance was created from.
const BASE_IMAGE: &str = "volatile.base_image";

/// Fails when Incus can't be read: empty lists would tell Core that
/// nothing runs.
pub async fn incus_lists() -> anyhow::Result<DockerLists> {
  let records = record::all()?;
  let client = IncusClient::new()?;
  let (instances, projects, images) = tokio::try_join!(
    client.all_instances(),
    client.projects(),
    client.all_images(),
  )?;
  Ok(convert(&records, &projects, &instances, &images))
}

fn convert(
  records: &[DeployRecord],
  projects: &[IncusProject],
  instances: &[IncusInstance],
  images: &[IncusImage],
) -> DockerLists {
  // Incus project name -> its record, for Komodo's projects only.
  let own = records
    .iter()
    .filter(|record| projects.iter().any(|p| record.owns(p)))
    .map(|record| (record.incus_project.as_str(), record))
    .collect::<HashMap<_, _>>();

  let mut containers = Vec::new();
  let mut states =
    HashMap::<&str, Vec<ContainerStateStatusEnum>>::new();
  for instance in instances {
    let Some(record) = own.get(instance.project.as_str()) else {
      continue;
    };
    if is_helper(instance) {
      continue;
    }
    let container = convert_instance(record, instance);
    states
      .entry(&record.incus_project)
      .or_default()
      .push(container.state);
    containers.push(container);
  }
  containers.sort_by(|a, b| {
    a.state.cmp(&b.state).then_with(|| a.name.cmp(&b.name))
  });

  // As `docker compose ls`, only projects which have containers.
  let mut projects = states
    .into_iter()
    .map(|(name, states)| ComposeProject {
      name: own[name].project.clone(),
      status: Some(project_status(&states)),
      compose_files: own[name].files.files.clone(),
    })
    .collect::<Vec<_>>();
  projects.sort_by(|a, b| {
    a.status.cmp(&b.status).then_with(|| a.name.cmp(&b.name))
  });

  let images = convert_images(
    images
      .iter()
      .filter(|image| own.contains_key(image.project.as_str())),
    &containers,
  );

  DockerLists {
    containers,
    projects,
    images,
    networks: Vec::new(),
    volumes: Vec::new(),
  }
}

/// Instances which are no container of a service: the incus-compose
/// sidecars, and one-off and temporary instances.
pub fn is_helper(instance: &IncusInstance) -> bool {
  is_true(instance, "user.healthcheck.daemon")
    || is_true(instance, "user.incus-compose.oneoff")
    || is_temporary(instance)
    || instance
      .config
      .get("user.dns.scope")
      .is_some_and(|scope| !scope.is_empty())
}

/// Made by incus-compose during `up` to fill a new volume from the
/// image. A cancelled `up` leaves it, and `down` doesn't see it.
pub fn is_temporary(instance: &IncusInstance) -> bool {
  is_true(instance, "user.incus-compose.temp")
}

fn is_true(instance: &IncusInstance, key: &str) -> bool {
  instance.config.get(key).is_some_and(|value| {
    matches!(
      value.to_lowercase().as_str(),
      "true" | "1" | "yes" | "on"
    )
  })
}

/// The compose service of an instance, as the compose file names it.
pub fn service_of(instance: &IncusInstance) -> Option<&str> {
  instance.config.get(SERVICE_LABEL).map(String::as_str)
}

fn convert_instance(
  record: &DeployRecord,
  instance: &IncusInstance,
) -> ContainerListItem {
  let config = &instance.config;
  let service = service_of(instance);
  let state = convert_state(instance.status_code);
  ContainerListItem {
    name: container_name(&record.project, service, &instance.name),
    id: config.get("volatile.uuid").cloned(),
    image: config.get(IMAGE_ALIAS).cloned(),
    image_id: config.get(BASE_IMAGE).cloned(),
    created: parse_timestamp(&instance.created_at),
    state,
    status: Some(instance.status.clone()),
    health: if state == ContainerStateStatusEnum::Running {
      convert_health(config)
    } else {
      HealthStatusEnum::None
    },
    ports: convert_ports(&instance.expanded_devices),
    compose_project: Some(record.project.clone()),
    compose_service: service.map(str::to_string),
    labels: config
      .iter()
      .filter_map(|(key, value)| {
        let label = key.strip_prefix("user.label.")?;
        Some((label.to_string(), value.clone()))
      })
      .collect(),
    ..Default::default()
  }
}

/// The name Docker Compose would give the container. Instance names
/// are only unique in their Incus project: two Stacks can both have
/// a `web-1`. An instance named by `container_name` keeps that name,
/// as with Docker.
fn container_name(
  project: &str,
  service: Option<&str>,
  instance: &str,
) -> String {
  let Some(service) = service else {
    return format!("{project}-{instance}");
  };
  let number =
    instance.rsplit_once('-').and_then(|(name, number)| {
      (name == service.to_lowercase().replace(['_', '.'], "-")
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit()))
      .then_some(number)
    });
  match number {
    Some(number) => format!("{project}-{service}-{number}"),
    None => instance.to_string(),
  }
}

/// From the status codes of the Incus API.
fn convert_state(status_code: u32) -> ContainerStateStatusEnum {
  match status_code {
    // Running, Thawed, Ready
    103 | 111 | 113 => ContainerStateStatusEnum::Running,
    // Stopped
    102 => ContainerStateStatusEnum::Exited,
    // Starting
    106 => ContainerStateStatusEnum::Restarting,
    // Stopping, Aborting
    107 | 108 => ContainerStateStatusEnum::Stopping,
    // Freezing, Frozen
    109 | 110 => ContainerStateStatusEnum::Paused,
    // Error
    112 => ContainerStateStatusEnum::Dead,
    _ => ContainerStateStatusEnum::Empty,
  }
}

/// The health ic-healthd writes on the instance.
fn convert_health(
  config: &HashMap<String, String>,
) -> HealthStatusEnum {
  // Without a test it only restarts the instance.
  if !config.contains_key(HEALTH_TEST) {
    return HealthStatusEnum::None;
  }
  match config.get(HEALTH_STATUS).map(String::as_str) {
    Some("healthy") => HealthStatusEnum::Healthy,
    Some("unhealthy") => HealthStatusEnum::Unhealthy,
    // Not known yet, or not a status known here: there is a check,
    // so not None. "stopped" is from before the start, this is only
    // asked for running containers.
    _ => HealthStatusEnum::Starting,
  }
}

/// Published ports are proxy devices:
/// `listen = tcp:0.0.0.0:8080`, `connect = tcp:127.0.0.1:80`.
fn convert_ports(
  devices: &HashMap<String, HashMap<String, String>>,
) -> Vec<Port> {
  let endpoint = |device: &HashMap<String, String>, key: &str| {
    let (typ, address) = device.get(key)?.split_once(':')?;
    let (ip, port) = address.rsplit_once(':')?;
    let ip = ip.trim_matches(['[', ']']).to_string();
    Some((typ.to_string(), ip, port.parse::<u16>().ok()?))
  };
  let mut ports = devices
    .values()
    .filter(|device| {
      device.get("type").is_some_and(|typ| typ == "proxy")
    })
    .filter_map(|device| {
      let (typ, ip, public_port) = endpoint(device, "listen")?;
      let (_, _, private_port) = endpoint(device, "connect")?;
      Some(Port {
        ip: Some(ip),
        private_port,
        public_port: Some(public_port),
        typ: match typ.as_str() {
          "tcp" => PortTypeEnum::TCP,
          "udp" => PortTypeEnum::UDP,
          _ => PortTypeEnum::EMPTY,
        },
      })
    })
    .collect::<Vec<_>>();
  ports.sort_by(|a, b| {
    (a.private_port, a.public_port, &a.ip, a.typ).cmp(&(
      b.private_port,
      b.public_port,
      &b.ip,
      b.typ,
    ))
  });
  ports
}

/// As `docker compose ls` writes it: `exited(1), running(2)`.
fn project_status(states: &[ContainerStateStatusEnum]) -> String {
  let mut counts = BTreeMap::<String, usize>::new();
  for state in states {
    let state = match state {
      ContainerStateStatusEnum::Empty => String::from("unknown"),
      state => state.to_string(),
    };
    *counts.entry(state).or_default() += 1;
  }
  counts
    .into_iter()
    .map(|(state, count)| format!("{state}({count})"))
    .collect::<Vec<_>>()
    .join(", ")
}

/// Each project has its own copy of an image: listed once.
///
/// The digests are left out: Incus has the digest of one platform,
/// Core compares with the one of the multi-platform index, and an
/// update would show all the time (see docs/incus/design.md).
fn convert_images<'a>(
  images: impl Iterator<Item = &'a IncusImage>,
  containers: &[ContainerListItem],
) -> Vec<ImageListItem> {
  let used = containers
    .iter()
    .filter_map(|container| container.image_id.as_deref())
    .collect::<HashSet<_>>();
  let mut by_id = BTreeMap::<&str, ImageListItem>::new();
  for image in images {
    let item = by_id.entry(&image.fingerprint).or_insert_with(|| {
      ImageListItem {
        id: image.fingerprint.clone(),
        name: image.fingerprint.clone(),
        created: parse_timestamp(&image.created_at)
          .unwrap_or_default(),
        size: image.size,
        in_use: used.contains(image.fingerprint.as_str()),
        ..Default::default()
      }
    });
    for alias in &image.aliases {
      if !item.tags.contains(&alias.name) {
        item.tags.push(alias.name.clone());
      }
    }
  }
  by_id
    .into_values()
    .map(|mut image| {
      image.tags.sort();
      if let Some(tag) = image.tags.first() {
        image.name = tag.clone();
      }
      image
    })
    .collect()
}

/// Unix seconds of the UTC time Incus writes:
/// `2026-12-17T07:38:11.540474754Z`.
fn parse_timestamp(timestamp: &str) -> Option<i64> {
  let (date, time) = timestamp.strip_suffix('Z')?.split_once('T')?;
  let mut date = date.split('-').map(|n| n.parse::<i64>().ok());
  let (year, month, day) =
    (date.next()??, date.next()??, date.next()??);
  let time = time.split('.').next()?;
  let mut time = time.split(':').map(|n| n.parse::<i64>().ok());
  let (hour, minute, second) =
    (time.next()??, time.next()??, time.next()??);
  // Days since 1970-01-01, counting years from March so the leap day
  // comes last.
  let (y, m) = if month > 2 {
    (year, month - 3)
  } else {
    (year - 1, month + 9)
  };
  let days = 365 * y + y.div_euclid(4) - y.div_euclid(100)
    + y.div_euclid(400)
    + (153 * m + 2) / 5
    + day
    - 1
    - 719468;
  Some(days * 86400 + hour * 3600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::incus::record::tests::record;

  /// Recorded from Incus 7.7 with the test stack `ktest` (a nginx
  /// with a healthcheck, and a busybox) and the sidecars, cut down
  /// to what is read here.
  fn fixture()
  -> (Vec<IncusInstance>, Vec<IncusProject>, Vec<IncusImage>) {
    (
      serde_json::from_str(include_str!("fixtures/instances.json"))
        .unwrap(),
      serde_json::from_str(include_str!("fixtures/projects.json"))
        .unwrap(),
      serde_json::from_str(include_str!("fixtures/images.json"))
        .unwrap(),
    )
  }

  #[test]
  fn only_projects_with_a_record_are_listed() {
    let (instances, projects, images) = fixture();
    for records in [vec![], vec![record("other", true)]] {
      let lists = convert(&records, &projects, &instances, &images);
      assert!(lists.containers.is_empty());
      assert!(lists.projects.is_empty());
      assert!(lists.images.is_empty());
    }
    // Made again by hand after Komodo's was removed: not Komodo's.
    let lists = convert(
      &[record("ktest", true)],
      &projects,
      &instances,
      &images,
    );
    assert!(lists.containers.is_empty());
  }

  #[test]
  fn instances_read_as_compose_containers() {
    let (mut instances, projects, images) = fixture();
    let records = [record("ktest", false)];
    let lists = convert(&records, &projects, &instances, &images);
    let containers = lists
      .containers
      .iter()
      .map(|c| {
        (
          c.name.as_str(),
          c.compose_project.as_deref().unwrap(),
          c.compose_service.as_deref().unwrap(),
          c.image.as_deref().unwrap(),
          c.state,
          c.health,
        )
      })
      .collect::<Vec<_>>();
    use ContainerStateStatusEnum::*;
    assert_eq!(
      containers,
      [
        (
          "ktest-tick-1",
          "ktest",
          "tick",
          "docker.io/library/busybox:1.37",
          Running,
          HealthStatusEnum::None
        ),
        (
          "ktest-web-1",
          "ktest",
          "web",
          "docker.io/library/nginx:alpine",
          Running,
          HealthStatusEnum::Healthy
        ),
      ]
    );
    assert_eq!(lists.projects.len(), 1);
    assert_eq!(lists.projects[0].name, "ktest");
    assert_eq!(
      lists.projects[0].status.as_deref(),
      Some("running(2)")
    );
    // Core finds the image of a container by its id.
    for container in &lists.containers {
      let image = lists
        .images
        .iter()
        .find(|image| Some(&image.id) == container.image_id.as_ref())
        .unwrap();
      assert_eq!(Some(&image.name), container.image.as_ref());
      assert!(image.in_use);
      assert!(image.digests.is_empty());
    }

    for instance in &mut instances {
      instance.status_code = 102;
      instance
        .config
        .insert(HEALTH_STATUS.to_string(), String::from("unhealthy"));
    }
    let lists = convert(&records, &projects, &instances, &images);
    for container in &lists.containers {
      assert_eq!(container.state, Exited);
      assert_eq!(container.health, HealthStatusEnum::None);
    }
    assert_eq!(
      lists.projects[0].status.as_deref(),
      Some("exited(2)")
    );
  }

  #[test]
  fn the_details_of_a_container_are_read() {
    let (mut instances, projects, images) = fixture();
    let web =
      instances.iter_mut().find(|i| i.name == "web-1").unwrap();
    web.expanded_devices.insert(
      String::from("port"),
      HashMap::from([
        (String::from("type"), String::from("proxy")),
        (String::from("listen"), String::from("tcp:0.0.0.0:8080")),
        (String::from("connect"), String::from("tcp:127.0.0.1:80")),
      ]),
    );
    let records = [record("ktest", false)];
    let lists = convert(&records, &projects, &instances, &images);
    let web = lists
      .containers
      .iter()
      .find(|c| c.name == "ktest-web-1")
      .unwrap();
    assert_eq!(
      web.id.as_deref(),
      Some("30f8c9c4-56ca-4f05-8953-2266e7c23c0f")
    );
    assert_eq!(web.created, Some(1797493119));
    assert_eq!(web.status.as_deref(), Some("Running"));
    assert_eq!(web.ports.len(), 1);
    assert_eq!(web.labels["incus-compose.service"], "web");
    assert!(!web.labels.contains_key("user.image_alias"));
  }

  #[test]
  fn helpers_are_no_containers() {
    for (key, value, helper) in [
      ("user.healthcheck.daemon", "true", true),
      ("user.incus-compose.oneoff", "true", true),
      ("user.incus-compose.temp", "true", true),
      ("user.incus-compose.temp", "false", false),
      ("user.dns.scope", "global", true),
      ("user.dns.scope", "", false),
      (SERVICE_LABEL, "web", false),
    ] {
      let instance = IncusInstance {
        config: [(key.to_string(), value.to_string())].into(),
        ..Default::default()
      };
      assert_eq!(is_helper(&instance), helper, "{key}={value}");
    }
  }

  #[test]
  fn states_are_read_from_the_status_code() {
    use ContainerStateStatusEnum::*;
    for (codes, state) in [
      (&[103, 111, 113][..], Running),
      (&[102], Exited),
      (&[106], Restarting),
      (&[107, 108], Stopping),
      (&[109, 110], Paused),
      (&[112], Dead),
      // Not known here: shown as unknown.
      (&[0, 100, 999], Empty),
    ] {
      for code in codes {
        assert_eq!(convert_state(*code), state, "{code}");
      }
    }
  }

  #[test]
  fn images_are_listed_once() {
    let image = |fingerprint: &str, aliases: &[&str]| {
      serde_json::from_value::<IncusImage>(serde_json::json!({
        "fingerprint": fingerprint,
        "project": "app",
        "size": 7,
        "created_at": "1970-01-01T00:00:05Z",
        "aliases": aliases
          .iter()
          .map(|name| serde_json::json!({ "name": name }))
          .collect::<Vec<_>>(),
      }))
      .unwrap()
    };
    let images = [
      image("aa", &["nginx:2", "nginx:1"]),
      image("aa", &["nginx:2"]),
      image("bb", &[]),
    ];
    let images = convert_images(images.iter(), &[]);
    let read = images
      .iter()
      .map(|image| (&*image.id, &*image.name, image.tags.len()))
      .collect::<Vec<_>>();
    // Without a tag it is named by its id.
    assert_eq!(read, [("aa", "nginx:1", 2), ("bb", "bb", 0)]);
    for image in images {
      assert_eq!((image.created, image.size), (5, 7));
      assert!(!image.in_use);
    }
  }

  #[test]
  fn containers_are_named_as_docker_compose_does() {
    for (service, instance, name) in [
      (Some("web"), "web-1", "my_app-web-1"),
      (Some("my_web"), "my-web-12", "my_app-my_web-12"),
      // container_name
      (Some("db"), "postgres", "postgres"),
      (Some("db"), "db-main", "db-main"),
      (None, "manual", "my_app-manual"),
    ] {
      assert_eq!(container_name("my_app", service, instance), name);
    }
  }

  #[test]
  fn health_is_read_from_the_healthd_status() {
    let health = |test: bool, status: Option<&str>| {
      let mut config = HashMap::new();
      if test {
        config.insert(HEALTH_TEST.to_string(), String::from("[]"));
      }
      if let Some(status) = status {
        config.insert(HEALTH_STATUS.to_string(), status.to_string());
      }
      convert_health(&config)
    };
    assert_eq!(
      health(false, Some("unknown")),
      HealthStatusEnum::None
    );
    assert_eq!(health(true, None), HealthStatusEnum::Starting);
    assert_eq!(
      health(true, Some("stopped")),
      HealthStatusEnum::Starting
    );
    assert_eq!(
      health(true, Some("unknown")),
      HealthStatusEnum::Starting
    );
    assert_eq!(
      health(true, Some("unhealthy")),
      HealthStatusEnum::Unhealthy
    );
  }

  #[test]
  fn proxy_devices_are_published_ports() {
    let proxy = |listen: &str, connect: &str| {
      HashMap::from([
        (String::from("type"), String::from("proxy")),
        (String::from("listen"), listen.to_string()),
        (String::from("connect"), connect.to_string()),
      ])
    };
    let ports = convert_ports(&HashMap::from([
      (
        String::from("a"),
        proxy("tcp:0.0.0.0:8080", "tcp:127.0.0.1:80"),
      ),
      (String::from("b"), proxy("udp:[::]:53", "udp:127.0.0.1:53")),
      (
        String::from("eth0"),
        HashMap::from([(String::from("type"), String::from("nic"))]),
      ),
    ]));
    let port = |ip: &str, private_port, public_port, typ| Port {
      ip: Some(ip.to_string()),
      private_port,
      public_port: Some(public_port),
      typ,
    };
    assert_eq!(
      ports,
      [
        port("::", 53, 53, PortTypeEnum::UDP),
        port("0.0.0.0", 80, 8080, PortTypeEnum::TCP),
      ]
    );
  }

  #[test]
  fn timestamps_parse() {
    for (timestamp, seconds) in [
      ("1970-01-01T00:00:00Z", Some(0)),
      ("2000-02-29T12:00:01Z", Some(951825601)),
      ("2026-12-17T07:38:11.540474754Z", Some(1797493091)),
      ("", None),
      ("2026-12-17", None),
    ] {
      assert_eq!(parse_timestamp(timestamp), seconds, "{timestamp}");
    }
  }
}
