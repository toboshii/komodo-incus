//! Container exec terminals for Incus (`incus exec`).
//!
//! Resolves a container name or `volatile.uuid` ID to a Komodo-owned
//! Incus project and instance, checks every name before it reaches
//! `incus exec`, and provides the environment (`INCUS_REMOTE=local`,
//! `INCUS_SOCKET`) so the CLI always talks to the local Incus daemon.

use std::collections::HashMap;

use anyhow::{Context, anyhow};

use super::{
  client::{IncusClient, IncusInstance, IncusProject},
  config,
  lists::{self, container_name, service_of},
  record::{self, DeployRecord},
};

/// Projects Incus and incus-compose use themselves; never exec into them.
const RESERVED_PROJECTS: [&str; 3] =
  ["default", "incus-compose", "incus-compose-cache"];

/// A resolved Incus instance inside a Komodo-owned project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInstance {
  pub incus_project: String,
  pub instance_name: String,
}

/// Validates a container name or ID passed to a terminal request.
///
/// Both Docker names/IDs and Incus `{project}-{service}-{n}` /
/// `volatile.uuid` values match `[a-zA-Z0-9][a-zA-Z0-9_.-]+`.
pub fn validate_container_id(container: &str) -> anyhow::Result<()> {
  let mut chars = container.chars();
  let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
    && !chars.as_str().is_empty()
    && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
  if valid {
    Ok(())
  } else {
    Err(anyhow!(
      "Invalid container name {container:?}: expected a container name or id"
    ))
  }
}

/// Validates an Incus project name before passing it to `incus exec`.
///
/// Rejects empty strings, reserved Incus projects, leading/trailing
/// hyphens, remote prefixes (`:`), path separators, whitespace, and
/// anything outside ASCII alphanumerics and `-`.
pub fn validate_incus_project_name(
  project: &str,
) -> anyhow::Result<()> {
  let valid = !project.is_empty()
    && project.starts_with(|c: char| c.is_ascii_alphanumeric())
    && !project.ends_with('-')
    && project
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-');
  if !valid {
    return Err(anyhow!(
      "Invalid Incus project name {project:?}: refusing to run incus exec"
    ));
  }
  if RESERVED_PROJECTS.contains(&project) {
    return Err(anyhow!(
      "Refusing to run incus exec in reserved Incus project {project:?}"
    ));
  }
  Ok(())
}

/// Validates an Incus instance name before passing it to `incus exec`.
///
/// Incus instance names are RFC 1123 hostnames (1..=63 ASCII
/// alphanumerics or `-`, not starting or ending with `-`). Rejecting
/// `:` also ensures `incus exec` can never interpret the argument as
/// `<remote>:<instance>`.
pub fn validate_incus_instance_name(
  instance: &str,
) -> anyhow::Result<()> {
  let valid = !instance.is_empty()
    && instance.len() <= 63
    && instance.starts_with(|c: char| c.is_ascii_alphanumeric())
    && !instance.ends_with('-')
    && instance
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-');
  if !valid {
    return Err(anyhow!(
      "Invalid Incus instance name {instance:?}: refusing to run incus exec"
    ));
  }
  Ok(())
}

/// Resolves `container` (a container name or `volatile.uuid` ID) to a
/// Komodo-owned Incus project and instance.
///
/// Fails closed if:
/// - `container` is not a valid container name or ID,
/// - deploy records or Incus cannot be read,
/// - no non-helper instance in a Komodo-owned project matches,
/// - more than one instance matches (asks for the container ID),
/// - the resolved project or instance name is unsafe for `incus exec`.
pub async fn resolve_container(
  container: &str,
) -> anyhow::Result<ResolvedInstance> {
  validate_container_id(container)?;
  let records = record::all()?;
  let client = IncusClient::new()?;
  let (instances, projects) =
    tokio::try_join!(client.all_instances(), client.projects())?;
  resolve_from(&records, &projects, &instances, container)
}

fn resolve_from(
  records: &[DeployRecord],
  projects: &[IncusProject],
  instances: &[IncusInstance],
  container: &str,
) -> anyhow::Result<ResolvedInstance> {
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
    if lists::is_helper(instance) {
      continue;
    }
    let name = container_name(
      &record.project,
      service_of(instance),
      &instance.name,
    );
    let id = instance.config.get("volatile.uuid").map(String::as_str);
    if id == Some(container) || name == container {
      matches.push(ResolvedInstance {
        incus_project: record.incus_project.clone(),
        instance_name: instance.name.clone(),
      });
    }
  }

  match matches.len() {
    0 => Err(anyhow!(
      "Container {container:?} was not found in any Komodo-managed Incus project."
    )),
    1 => {
      let resolved = matches.into_iter().next().unwrap();
      validate_incus_project_name(&resolved.incus_project)?;
      validate_incus_instance_name(&resolved.instance_name)?;
      Ok(resolved)
    }
    _ => {
      matches.sort_by(|a, b| {
        a.incus_project
          .cmp(&b.incus_project)
          .then_with(|| a.instance_name.cmp(&b.instance_name))
      });
      let found = matches
        .iter()
        .map(|m| format!("{}/{}", m.incus_project, m.instance_name))
        .collect::<Vec<_>>()
        .join(", ");
      Err(anyhow!(
        "Container name {container:?} matches multiple Incus instances ({found}); specify the container ID instead."
      ))
    }
  }
}

/// Builds the `incus exec` command line for a resolved instance.
///
/// Validates the project name, instance name, and exec command before
/// formatting so the command line is safe for `shlex::split`.
pub fn build_exec_command(
  resolved: &ResolvedInstance,
  command: &str,
) -> anyhow::Result<String> {
  validate_incus_project_name(&resolved.incus_project)?;
  validate_incus_instance_name(&resolved.instance_name)?;
  let tokens = shlex::split(command)
    .with_context(|| format!("Invalid exec command {command:?}"))?;
  if tokens.first().is_none_or(String::is_empty) {
    return Err(anyhow!(
      "Invalid exec command {command:?}: command cannot be empty"
    ));
  }
  let bin = incus_bin();
  Ok(format!(
    "{bin} exec --force-local --project {} -t -- {} {command}",
    resolved.incus_project, resolved.instance_name
  ))
}

/// Environment variables passed to `incus exec` so it always targets
/// the configured local Incus socket and never a user's default remote.
pub fn exec_env() -> Vec<(String, String)> {
  vec![
    (String::from("INCUS_REMOTE"), String::from("local")),
    (
      String::from("INCUS_SOCKET"),
      config().incus_socket.display().to_string(),
    ),
  ]
}

fn incus_bin() -> String {
  #[cfg(test)]
  if let Some(bin) = super::fake::incus_bin() {
    return bin;
  }
  String::from("incus")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::incus::record::ComposeFiles;

  fn record(
    id: &str,
    project: &str,
    incus_project: &str,
  ) -> DeployRecord {
    DeployRecord {
      id: id.to_string(),
      project: project.to_string(),
      incus_project: incus_project.to_string(),
      files: ComposeFiles {
        directory: String::from("/srv/app"),
        files: vec![String::from("/srv/app/compose.yaml")],
        env_files: Vec::new(),
      },
      incus_compose_version: None,
      deployed_at: 0,
    }
  }

  fn project(name: &str, mark: Option<&str>) -> IncusProject {
    let mut config = HashMap::new();
    if let Some(mark) = mark {
      config
        .insert(String::from("user.komodo.record"), mark.to_string());
    }
    IncusProject {
      name: name.to_string(),
      config,
    }
  }

  fn instance(
    project: &str,
    name: &str,
    service: Option<&str>,
    uuid: Option<&str>,
    extra: &[(&str, &str)],
  ) -> IncusInstance {
    let mut config = HashMap::new();
    if let Some(service) = service {
      config.insert(
        String::from("user.label.incus-compose.service"),
        service.to_string(),
      );
    }
    if let Some(uuid) = uuid {
      config.insert(String::from("volatile.uuid"), uuid.to_string());
    }
    for (k, v) in extra {
      config.insert((*k).to_string(), (*v).to_string());
    }
    IncusInstance {
      name: name.to_string(),
      project: project.to_string(),
      status: String::from("Running"),
      status_code: 103,
      created_at: String::from("2026-12-17T00:00:00Z"),
      config,
      expanded_devices: HashMap::new(),
    }
  }

  #[test]
  fn validates_container_ids() {
    for valid in [
      "app-web-1",
      "my_app-web_svc-1",
      "550e8400-e29b-41d4-a716-446655440000",
      "a1",
      "app.v2",
    ] {
      assert!(validate_container_id(valid).is_ok(), "{valid}");
    }
    for invalid in [
      "",
      "a",
      "-t",
      "--project",
      "local:web-1",
      "web 1",
      "web/1",
      "web;id",
      "_web",
      ".web",
      "wéb",
    ] {
      assert!(validate_container_id(invalid).is_err(), "{invalid}");
    }
  }

  #[test]
  fn validates_incus_project_names() {
    for valid in ["app", "my-app", "a", "p1-2"] {
      assert!(validate_incus_project_name(valid).is_ok(), "{valid}");
    }
    for invalid in [
      "",
      "-app",
      "app-",
      "default",
      "incus-compose",
      "incus-compose-cache",
      "my_app",
      "my.app",
      "remote:app",
      "app/sub",
      "app name",
      "app;id",
      "äpp",
    ] {
      assert!(
        validate_incus_project_name(invalid).is_err(),
        "{invalid}"
      );
    }
  }

  #[test]
  fn validates_incus_instance_names() {
    let max_len = "a".repeat(63);
    let too_long = "a".repeat(64);
    for valid in ["a", "web-1", "App-01", max_len.as_str()] {
      assert!(validate_incus_instance_name(valid).is_ok(), "{valid}");
    }
    for invalid in [
      "",
      too_long.as_str(),
      "-web",
      "web-",
      "local:web-1",
      "web_1",
      "web.1",
      "web 1",
      "web/1",
      "web;id",
      "wéb",
    ] {
      assert!(
        validate_incus_instance_name(invalid).is_err(),
        "{invalid}"
      );
    }
  }

  #[test]
  fn resolves_by_name_and_by_uuid_in_owned_project() {
    let records = [record("rec-1", "my_app", "my-app")];
    let projects = [project("my-app", Some("rec-1"))];
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let instances =
      [instance("my-app", "web-1", Some("web"), Some(uuid), &[])];

    let expected = ResolvedInstance {
      incus_project: String::from("my-app"),
      instance_name: String::from("web-1"),
    };
    assert_eq!(
      resolve_from(&records, &projects, &instances, "my_app-web-1")
        .unwrap(),
      expected
    );
    assert_eq!(
      resolve_from(&records, &projects, &instances, uuid).unwrap(),
      expected
    );
  }

  #[test]
  fn refuses_unowned_or_mismarked_projects() {
    let records = [record("rec-1", "app", "app")];
    let projects = [
      project("default", None),
      project("foreign", None),
      // Exists with a different mark (recreated or another Periphery).
      project("app", Some("other-rec")),
    ];
    let instances = [
      instance(
        "default",
        "web-1",
        Some("web"),
        Some("u-default"),
        &[],
      ),
      instance(
        "foreign",
        "web-1",
        Some("web"),
        Some("u-foreign"),
        &[],
      ),
      instance("app", "web-1", Some("web"), Some("u-app"), &[]),
    ];

    for query in [
      "default-web-1",
      "u-default",
      "foreign-web-1",
      "u-foreign",
      "app-web-1",
      "u-app",
    ] {
      let err = resolve_from(&records, &projects, &instances, query)
        .unwrap_err()
        .to_string();
      assert!(
        err.contains("not found in any Komodo-managed Incus project"),
        "{query}: {err}"
      );
    }
  }

  #[test]
  fn refuses_helper_instances_in_owned_project() {
    let records = [record("rec-1", "app", "app")];
    let projects = [project("app", Some("rec-1"))];
    let instances = [
      instance(
        "app",
        "healthd",
        None,
        Some("u-healthd"),
        &[("user.healthcheck.daemon", "true")],
      ),
      instance(
        "app",
        "dns",
        None,
        Some("u-dns"),
        &[("user.dns.scope", "app")],
      ),
      instance(
        "app",
        "web-run-1",
        Some("web"),
        Some("u-oneoff"),
        &[("user.incus-compose.oneoff", "true")],
      ),
      instance(
        "app",
        "ic-seed",
        None,
        Some("u-temp"),
        &[("user.incus-compose.temp", "true")],
      ),
    ];

    for query in [
      "app-healthd",
      "u-healthd",
      "app-dns",
      "u-dns",
      "web-run-1",
      "u-oneoff",
      "app-ic-seed",
      "u-temp",
    ] {
      let err = resolve_from(&records, &projects, &instances, query)
        .unwrap_err()
        .to_string();
      assert!(
        err.contains("not found in any Komodo-managed Incus project"),
        "{query}: {err}"
      );
    }
  }

  #[test]
  fn refuses_ambiguous_container_name_and_asks_for_id() {
    let records = [
      record("rec-a", "alpha", "alpha"),
      record("rec-b", "beta", "beta"),
    ];
    let projects = [
      project("alpha", Some("rec-a")),
      project("beta", Some("rec-b")),
    ];
    // Both stacks set custom `container_name: shared-app`.
    let instances = [
      instance(
        "alpha",
        "shared-app",
        Some("web"),
        Some("uuid-alpha"),
        &[],
      ),
      instance(
        "beta",
        "shared-app",
        Some("web"),
        Some("uuid-beta"),
        &[],
      ),
    ];

    let err =
      resolve_from(&records, &projects, &instances, "shared-app")
        .unwrap_err()
        .to_string();
    assert!(
      err.contains("matches multiple Incus instances"),
      "{err}"
    );
    assert!(err.contains("alpha/shared-app"), "{err}");
    assert!(err.contains("beta/shared-app"), "{err}");
    assert!(err.contains("container ID"), "{err}");

    // Specifying the ID resolves unambiguously.
    assert_eq!(
      resolve_from(&records, &projects, &instances, "uuid-beta")
        .unwrap(),
      ResolvedInstance {
        incus_project: String::from("beta"),
        instance_name: String::from("shared-app"),
      }
    );
  }

  #[test]
  fn refuses_unsafe_resolved_names() {
    let records = [record("rec-1", "app", "default")];
    let projects = [project("default", Some("rec-1"))];
    let instances =
      [instance("default", "web-1", Some("web"), None, &[])];
    let err =
      resolve_from(&records, &projects, &instances, "app-web-1")
        .unwrap_err()
        .to_string();
    assert!(err.contains("reserved Incus project"), "{err}");

    let records = [record("rec-2", "app", "app")];
    let projects = [project("app", Some("rec-2"))];
    let instances =
      [instance("app", "remote:web", None, Some("u1"), &[])];
    let err = resolve_from(&records, &projects, &instances, "u1")
      .unwrap_err()
      .to_string();
    assert!(err.contains("Invalid Incus instance name"), "{err}");
  }

  #[test]
  fn builds_exec_command_and_rejects_bad_commands() {
    let resolved = ResolvedInstance {
      incus_project: String::from("my-app"),
      instance_name: String::from("web-1"),
    };
    assert_eq!(
      build_exec_command(&resolved, "sh").unwrap(),
      "incus exec --force-local --project my-app -t -- web-1 sh"
    );
    assert_eq!(
      build_exec_command(&resolved, "sh -c \"echo hi\"").unwrap(),
      "incus exec --force-local --project my-app -t -- web-1 sh -c \"echo hi\""
    );

    for bad in ["", "   ", "''", "\"\"", "sh -c \"unclosed"] {
      assert!(
        build_exec_command(&resolved, bad).is_err(),
        "expected error for {bad:?}"
      );
    }

    let bad_project = ResolvedInstance {
      incus_project: String::from("--bad"),
      instance_name: String::from("web-1"),
    };
    assert!(build_exec_command(&bad_project, "sh").is_err());

    let bad_instance = ResolvedInstance {
      incus_project: String::from("my-app"),
      instance_name: String::from("local:web-1"),
    };
    assert!(build_exec_command(&bad_instance, "sh").is_err());
  }
}
