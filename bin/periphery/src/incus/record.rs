//! Which Incus projects are Komodo's, and the files they were
//! deployed from.
//!
//! incus-compose adopts an existing Incus project of the same name
//! without asking who made it, and needs the compose files for every
//! command. So Periphery writes a record at each deploy, and touches
//! no project without one.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::{Arc, LazyLock, Mutex},
};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
  client::{IncusClient, IncusProject},
  config,
};

/// The config key of an Incus project which holds the id of its
/// deploy record. It tells the project Komodo created from one made
/// by hand later, under the same name.
const RECORD_KEY: &str = "user.komodo.record";

/// Projects incus-compose and Incus use themselves.
const RESERVED: [&str; 3] =
  ["default", "incus-compose", "incus-compose-cache"];

/// The files incus-compose is given for a project. Absolute paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComposeFiles {
  /// The directory of the first compose file: relative paths in the
  /// files are relative to it.
  pub directory: String,
  pub files: Vec<String>,
  pub env_files: Vec<String>,
}

impl ComposeFiles {
  /// The files which aren't on the host any more.
  pub fn missing(&self) -> Vec<&str> {
    self
      .files
      .iter()
      .chain(&self.env_files)
      .map(String::as_str)
      .filter(|path| !Path::new(path).exists())
      .collect()
  }
}

/// Holds no secret values: the env files are named, not read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployRecord {
  pub id: String,
  /// The compose project, as Core names it.
  pub project: String,
  /// The Incus project, see [incus_project_name].
  pub incus_project: String,
  #[serde(flatten)]
  pub files: ComposeFiles,
  pub incus_compose_version: Option<String>,
  pub deployed_at: i64,
}

/// Compose-file options incus-compose applies when creating a new
/// Incus project (`EnsureProject` / `createProject`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectCreateOptions {
  /// Top-level `x-incus` project config from the merged compose YAML.
  pub x_incus: HashMap<String, String>,
  /// Network driver from `x-incus-compose` (`auto`, `bridge`, or `ovn`).
  pub network_driver: Option<String>,
  /// Reason to refuse project creation if the project would get
  /// `features.networks=true` (NAT published port, `include`/`extends`,
  /// unreadable port, `--network-driver` in `extra_args`, or
  /// `INCUS_COMPOSE_NETWORK_DRIVER`).
  pub refuse_if_features_networks: Option<String>,
}

impl DeployRecord {
  /// Whether `project` is the Incus project of this record.
  /// An unmarked Incus project is never owned by Komodo.
  pub fn owns(&self, project: &IncusProject) -> bool {
    project.name == self.incus_project
      && project.config.get(RECORD_KEY) == Some(&self.id)
  }
}

/// The Incus project incus-compose uses for a compose project, as
/// its `SanitizeProjectName` changes it.
pub fn incus_project_name(project: &str) -> anyhow::Result<String> {
  let valid = project.starts_with(|c: char| {
    c.is_ascii_lowercase() || c.is_ascii_digit()
  }) && project.chars().all(|c| {
    c.is_ascii_lowercase()
      || c.is_ascii_digit()
      || matches!(c, '_' | '-')
  });
  if !valid {
    return Err(anyhow!(
      "Invalid project name {project:?}: only lowercase letters, digits, - and _ are allowed, starting with a letter or digit"
    ));
  }
  // The slug library merges dashes and trims, then `_` becomes `-`.
  let mut name = String::with_capacity(project.len());
  for c in project.chars() {
    if c != '-' || !name.ends_with('-') {
      name.push(c);
    }
  }
  let name = name.trim_matches(['-', '_']).replace('_', "-");
  if RESERVED.contains(&name.as_str()) {
    return Err(anyhow!(
      "The project name {project:?} is reserved by Incus. Set another project name on the Stack."
    ));
  }
  Ok(name)
}

/// What a project on the host is to Komodo.
#[derive(Debug)]
pub enum Ownership {
  /// Komodo's, and it exists in Incus.
  Own(DeployRecord),
  /// It doesn't exist in Incus.
  Missing,
}

/// Looks up a compose project. Fails when a project of its name
/// exists in Incus which Komodo didn't create: it must not be
/// changed.
pub async fn ownership(
  client: &IncusClient,
  project: &str,
) -> anyhow::Result<Ownership> {
  let name = incus_project_name(project)?;
  let record = read(&records_dir(), &name)?;
  let existing = client.project(&name).await?;
  decide(project, &name, record, existing.as_ref())
}

fn decide(
  project: &str,
  name: &str,
  record: Option<DeployRecord>,
  existing: Option<&IncusProject>,
) -> anyhow::Result<Ownership> {
  let Some(existing) = existing else {
    return Ok(Ownership::Missing);
  };
  match record {
    Some(record) if record.owns(existing) => {
      if record.project == project {
        Ok(Ownership::Own(record))
      } else {
        Err(anyhow!(
          "The Incus project '{name}' is already held by compose project '{}'. If two Stacks share this name, set another project name on one of them. If you renamed '{}' to '{project}', remove the old Incus project '{name}' yourself with `incus project delete --force {name}` (WARNING: `--force` deletes all remaining volumes, their data, instances, and cached images in '{name}').",
          record.project,
          record.project
        ))
      }
    }
    _ if existing.config.contains_key(RECORD_KEY) => Err(anyhow!(
      "The Incus project '{name}' was created by Komodo, but not from the deploy records of this Periphery (in {}). Nothing was changed.",
      records_dir().display()
    )),
    _ => Err(anyhow!(
      "The Incus project '{name}' already exists and was not created by Komodo. Nothing was changed. Set another project name on the Stack, or remove that Incus project yourself."
    )),
  }
}

/// Serializes deploy-record writes and project creation per record
/// file path so two concurrent first deploys of the same Incus
/// project name cannot race and overwrite or remove the winner's
/// record.
fn project_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
  static LOCKS: LazyLock<
    Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
  > = LazyLock::new(|| Mutex::new(HashMap::new()));
  LOCKS
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .entry(path.to_path_buf())
    .or_default()
    .clone()
}

/// Builds the Incus project config that incus-compose would pass to
/// `CreateProject`, plus Komodo's ownership mark.
async fn build_project_config(
  client: &IncusClient,
  record_id: &str,
  options: &ProjectCreateOptions,
) -> anyhow::Result<HashMap<String, String>> {
  let mut config = HashMap::from([(
    String::from("features.profiles"),
    String::from("true"),
  )]);
  for (key, value) in &options.x_incus {
    config.insert(key.clone(), value.clone());
  }
  if !config.contains_key("features.networks") {
    let driver = options
      .network_driver
      .as_deref()
      .filter(|d| !d.is_empty())
      .unwrap_or("auto");
    match driver {
      "bridge" => {}
      "ovn" | "auto" => {
        let server = client.server().await?;
        if server.has_incus_75() {
          if client.probe_ovn(&server).await {
            config.insert(
              String::from("features.networks"),
              String::from("true"),
            );
          } else if driver == "ovn" {
            return Err(anyhow!(
              "Incus server does not support OVN networks"
            ));
          }
        }
      }
      _ => {
        return Err(anyhow!(
          "Invalid x-incus-compose network driver: expected auto, bridge or ovn"
        ));
      }
    }
  }
  if config.get("features.networks").map(String::as_str)
    == Some("true")
    && let Some(reason) = &options.refuse_if_features_networks
  {
    return Err(anyhow!("{reason}"));
  }
  // Last, so x-incus cannot drop or overwrite Komodo's ownership mark.
  config.insert(RECORD_KEY.to_string(), record_id.to_string());
  Ok(config)
}

/// Writes the record for a deploy of `project`, and creates the
/// marked Incus project if it does not exist yet. This comes before
/// any command which uses the Incus project: even if that command is
/// cancelled or Periphery restarts, the project is already marked as
/// Komodo's, and an unmarked project is never owned.
pub async fn begin_deploy(
  client: &IncusClient,
  project: &str,
  files: ComposeFiles,
  incus_compose_version: Option<String>,
  create_options: &ProjectCreateOptions,
) -> anyhow::Result<DeployRecord> {
  let incus_project = incus_project_name(project)?;
  let dir = records_dir();
  let lock = project_lock(&record_path(&dir, &incus_project));
  let _guard = lock.lock().await;

  // Re-check ownership under the lock so a concurrent first deploy
  // of the same Incus project name cannot overwrite or remove the
  // winner's record.
  let existing_record = read(&dir, &incus_project)?;
  let existing_project = client.project(&incus_project).await?;
  let ownership = decide(
    project,
    &incus_project,
    existing_record,
    existing_project.as_ref(),
  )?;

  let (id, is_new) = match ownership {
    Ownership::Own(record) => (record.id, false),
    Ownership::Missing => (Uuid::new_v4().to_string(), true),
  };
  let create_config = if is_new {
    Some(build_project_config(client, &id, create_options).await?)
  } else {
    None
  };
  let record = DeployRecord {
    id,
    project: project.to_string(),
    incus_project,
    files,
    incus_compose_version,
    deployed_at: komodo_client::entities::komodo_timestamp(),
  };
  write(&dir, &record)?;
  if let Some(config) = create_config {
    let description = format!("incus-compose: {project}");
    if let Err(e) = client
      .create_project(&record.incus_project, &description, &config)
      .await
    {
      // Keep the record after every failed or unknown create so a
      // retry can recover if Incus created the marked project despite
      // the error. Keeping a record is safe: an unmarked project is
      // never owned.
      return Err(e).context("Failed to create the Incus project");
    }
  }
  Ok(record)
}

/// Removes the record of a project which isn't in Incus any more.
/// Takes the same per-project lock as [begin_deploy] and re-checks
/// Incus under the lock so `down` cannot remove the record of a
/// concurrent first deploy.
pub async fn forget(
  client: &IncusClient,
  project: &str,
) -> anyhow::Result<()> {
  let incus_project = incus_project_name(project)?;
  let path = record_path(&records_dir(), &incus_project);
  let lock = project_lock(&path);
  let _guard = lock.lock().await;
  if client.project(&incus_project).await?.is_some() {
    return Ok(());
  }
  match std::fs::remove_file(&path) {
    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
      Err(e).with_context(|| format!("Failed to remove {path:?}"))
    }
    _ => Ok(()),
  }
}

/// Every record. One which can't be read is an error, rather than
/// showing its Stack as not deployed.
pub fn all() -> anyhow::Result<Vec<DeployRecord>> {
  read_all(&records_dir())
}

fn read_all(dir: &Path) -> anyhow::Result<Vec<DeployRecord>> {
  let entries = match std::fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
      return Ok(Vec::new());
    }
    Err(e) => {
      return Err(e)
        .with_context(|| format!("Failed to read {dir:?}"));
    }
  };
  let mut records = Vec::new();
  for entry in entries {
    let path = entry?.path();
    if path.extension().is_some_and(|ext| ext == "json")
      && let Some(name) = path.file_stem().and_then(|s| s.to_str())
      && let Some(record) = read(dir, name)?
    {
      records.push(record);
    }
  }
  Ok(records)
}

fn records_dir() -> PathBuf {
  config().root_directory.join("incus").join("records")
}

/// `name` is from [incus_project_name], so it is safe in a path.
fn record_path(dir: &Path, name: &str) -> PathBuf {
  dir.join(format!("{name}.json"))
}

fn read(
  dir: &Path,
  name: &str,
) -> anyhow::Result<Option<DeployRecord>> {
  let path = record_path(dir, name);
  let contents = match std::fs::read(&path) {
    Ok(contents) => contents,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
      return Ok(None);
    }
    Err(e) => {
      return Err(e)
        .with_context(|| format!("Failed to read {path:?}"));
    }
  };
  serde_json::from_slice(&contents)
    .map(Some)
    .with_context(|| format!("Invalid deploy record {path:?}"))
}

fn write(dir: &Path, record: &DeployRecord) -> anyhow::Result<()> {
  let path = record_path(dir, &record.incus_project);
  // Atomic, and only readable by the Periphery user.
  mogh_secret_file::write(&path, serde_json::to_vec_pretty(record)?)
    .with_context(|| format!("Failed to write {path:?}"))
}

#[cfg(test)]
pub mod tests {
  use super::*;
  use crate::{incus::fake::FakeIncus, test_dir::test_dir};

  pub fn record(project: &str) -> DeployRecord {
    DeployRecord {
      id: format!("id-{project}"),
      project: project.to_string(),
      incus_project: incus_project_name(project).unwrap(),
      files: ComposeFiles {
        directory: String::from("/stacks/app"),
        files: vec![String::from("/stacks/app/compose.yaml")],
        env_files: vec![String::from("/stacks/app/.env")],
      },
      incus_compose_version: None,
      deployed_at: 5,
    }
  }

  fn existing(name: &str, mark: Option<&str>) -> IncusProject {
    IncusProject {
      name: name.to_string(),
      config: mark
        .map(|id| (RECORD_KEY.to_string(), id.to_string()))
        .into_iter()
        .collect(),
      ..Default::default()
    }
  }

  #[test]
  fn project_names_are_changed_as_incus_compose_does() {
    for (project, name) in [
      ("app", "app"),
      ("my_app", "my-app"),
      ("my--app", "my-app"),
      ("my__app", "my--app"),
      ("app_", "app"),
      ("app-1", "app-1"),
    ] {
      assert_eq!(incus_project_name(project).unwrap(), name);
    }
    for project in [
      "",
      "My-App",
      "../app",
      "-app",
      "a b",
      "default",
      "incus-compose",
      "incus_compose",
      "incus-compose-cache",
    ] {
      incus_project_name(project).unwrap_err();
    }
  }

  #[test]
  fn only_projects_komodo_created_are_its_own() {
    let check = |project: &str, record, existing: IncusProject| {
      let name = incus_project_name(project).unwrap();
      decide(project, &name, record, Some(&existing))
    };
    assert!(matches!(
      decide("app", "app", Some(record("app")), None).unwrap(),
      Ownership::Missing
    ));
    // Made by hand: no record, or unmarked even with a record on disk.
    for record in [None, Some(record("app"))] {
      let e =
        check("app", record, existing("app", None)).unwrap_err();
      assert!(e.to_string().contains("not created by Komodo"), "{e}");
    }
    assert!(matches!(
      check(
        "app",
        Some(record("app")),
        existing("app", Some("id-app"))
      )
      .unwrap(),
      Ownership::Own(_)
    ));
    // Komodo's, but the records are gone or another Periphery's.
    for record in [None, Some(record("app"))] {
      let e = check("app", record, existing("app", Some("other")))
        .unwrap_err();
      assert!(e.to_string().contains("deploy records"), "{e}");
    }
    // `my_app` and `my-app` are the same Incus project.
    let e = check(
      "my-app",
      Some(record("my_app")),
      existing("my-app", Some("id-my_app")),
    )
    .unwrap_err();
    assert!(
      e.to_string()
        .contains("is already held by compose project 'my_app'"),
      "{e}"
    );
    assert!(
      e.to_string()
        .contains("incus project delete --force my-app"),
      "{e}"
    );
    assert!(
      e.to_string().contains("deletes all remaining volumes"),
      "{e}"
    );
    assert!(!e.to_string().contains("destroy it first"), "{e}");
  }

  #[test]
  fn missing_checks_both_compose_and_env_files() {
    let dir = test_dir("incus-missing-files");
    let compose = dir.join("compose.yaml");
    let env = dir.join(".env");
    std::fs::write(&compose, "services: {}\n").unwrap();
    let files = ComposeFiles {
      directory: dir.display().to_string(),
      files: vec![compose.display().to_string()],
      env_files: vec![env.display().to_string()],
    };
    assert_eq!(files.missing(), [env.display().to_string()]);
    std::fs::write(&env, "A=1\n").unwrap();
    assert!(files.missing().is_empty());
  }

  #[test]
  fn records_are_private_files() {
    let dir = test_dir("incus-records");
    let dir = dir.join("records");
    assert!(read_all(&dir).unwrap().is_empty());
    assert!(read(&dir, "my-app").unwrap().is_none());
    let record = record("my_app");
    write(&dir, &record).unwrap();
    assert_eq!(read(&dir, "my-app").unwrap().unwrap(), record);
    assert_eq!(read_all(&dir).unwrap(), [record]);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir.join("my-app.json"))
      .unwrap()
      .permissions()
      .mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::write(dir.join("broken.json"), "{").unwrap();
    read_all(&dir).unwrap_err();
    // Not a directory: no "there are no records".
    read_all(&dir.join("broken.json")).unwrap_err();
  }

  #[tokio::test]
  async fn a_record_which_stays_is_an_error() {
    let fake = FakeIncus::start("forget");
    let client = IncusClient::new().unwrap();
    forget(&client, "app").await.unwrap();
    let path = fake.path("root/incus/records/app.json");
    std::fs::create_dir_all(&path).unwrap();
    forget(&client, "app").await.unwrap_err();
  }

  #[tokio::test]
  async fn build_project_config_rejects_unknown_driver() {
    let _fake = FakeIncus::start("unknown-drv");
    let client = IncusClient::new().unwrap();
    let opts = ProjectCreateOptions {
      network_driver: Some(String::from("secret_bogus")),
      ..Default::default()
    };
    let e = build_project_config(&client, "id-1", &opts)
      .await
      .unwrap_err();
    let msg = e.to_string();
    assert!(
      msg.contains("Invalid x-incus-compose network driver"),
      "{msg}"
    );
    assert!(!msg.contains("secret_bogus"), "{msg}");
  }
}
