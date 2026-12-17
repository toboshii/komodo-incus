//! Deploys and changes Stacks with the `incus-compose` CLI.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
};

use anyhow::{Context, anyhow};
use command::{
  CommandOptions, KomodoCommandMode,
  run_komodo_command_with_sanitization,
};
use formatting::format_serror;
use komodo_client::entities::{
  all_logs_success,
  stack::Stack,
  update::{Log, file_contents_stage},
};
use periphery_client::api::{DeployStackResponse, compose::*};
use shell_escape::unix::escape;
use tokio_util::sync::CancellationToken;

use crate::{
  api::Args,
  deploy::RunningDeploy,
  docker::compose::parse_compose_services,
  stack::{
    StackRun, log_missing_files, prepare_stack, run_deploy_hook,
    validate_files,
  },
};

use super::{
  client::{IncusClient, IncusInstance},
  config,
  host::{helper_image, incus_compose_version},
  lists::{
    is_helper, is_project_network, is_sidecar, is_temporary,
    service_of,
  },
  record::{
    self, ComposeFiles, DeployRecord, Ownership, ProjectCreateOptions,
  },
};

const CANCELLED_NOTE: &str = "The deploy was cancelled while Incus was changing the Stack. Its containers can be running, stopped or gone, depending on the moment. Deploy again to bring it up.";

// ========
//  DEPLOY
// ========

pub async fn up(
  ComposeUp {
    mut stack,
    repo,
    services,
    git_token,
    registry_token: _,
    mut replacers,
  }: ComposeUp,
  args: &Args,
) -> anyhow::Result<DeployStackResponse> {
  let deploy = RunningDeploy::register(&stack.id, args.id);
  let mut res = DeployStackResponse::default();

  // Before anything is written or run.
  if let Err(e) = check_stack(&stack) {
    res.logs.push(error_log("Check Stack", e));
    return Ok(res);
  }

  let Some(StackRun {
    run_directory,
    env_file_path,
    written_secrets,
  }) = prepare_stack(
    &mut stack,
    repo.as_ref(),
    git_token,
    &mut replacers,
    &mut res,
    args,
  )
  .await?
  else {
    return Ok(res);
  };

  // From here on a failure goes in the logs, to keep the ones of
  // what ran, as in the Docker ComposeUp.

  validate_files(&stack, &run_directory, &written_secrets, &mut res)
    .await;
  if !all_logs_success(&res.logs) {
    return Ok(res);
  }

  // Might differ from the current name, if the Stack was renamed.
  let last_project = stack.project_name(false);
  let project = stack.project_name(true);

  let start = async {
    let client = IncusClient::new()?;
    let files = compose_files(
      &stack,
      &run_directory,
      env_file_path.as_deref(),
    )?;
    let version = incus_compose_version().await?;
    // Refuses a project Komodo didn't create.
    let ownership = record::ownership(&client, &project).await?;
    let last = if last_project == project {
      None
    } else {
      match record::ownership(&client, &last_project).await? {
        Ownership::Own(record) => Some(record),
        // Nothing to take down.
        Ownership::Missing => None,
      }
    };
    anyhow::Ok((client, files, version, ownership, last))
  };
  let (client, files, version, ownership, last) = match start.await {
    Ok(start) => start,
    Err(e) => {
      res.logs.push(error_log("Check Incus Project", e));
      return Ok(res);
    }
  };

  for file in incus_override_files(&files) {
    res.logs.push(Log::simple(
      "Incus Override File",
      format!(
        "incus-compose also reads {file}. Komodo doesn't see changes to it unless it is one of the files of the Stack."
      ),
    ));
  }

  if let Some(log) = run_deploy_hook(
    "Pre Deploy",
    &stack.config.pre_deploy,
    &run_directory,
    &replacers,
    deploy.cancel(),
  )
  .await
  {
    res.logs.push(log);
    if !all_logs_success(&res.logs) {
      return Ok(res);
    }
  }

  // A rename moves the whole project, see the Docker ComposeUp.
  let services = if !services.is_empty() && last_project != project {
    res.logs.push(Log::simple(
      "Deploy All Services",
      format!(
        "Project renamed '{last_project}' -> '{project}', deploying all services."
      ),
    ));
    Vec::new()
  } else {
    services
  };

  let run = Run {
    project: &project,
    files: &files,
    replacers: &replacers,
    cancel: Some(deploy.cancel()),
  };

  // The services, with their images after the interpolation. Only
  // read here: incus-compose must not be given this output as a
  // file, it writes `$$` as `$`.
  {
    let mut log = run
      .unsanitized(file_contents_stage::COMPOSE_CONFIG, &["config"])
      .await;
    let parsed = if log.success {
      res.merged_config =
        command::replace_secrets(&log.stdout, &replacers).into();
      parse_compose_services(&log.stdout, &project, &mut res.services)
    } else {
      Ok(())
    };
    log.sanitize(&replacers);
    res.logs.push(log);
    if let Err(e) = parsed {
      res.logs.push(error_log("Parse Compose Services", e));
    }
    if !all_logs_success(&res.logs) {
      return Ok(res);
    }
  }

  let create_options = match load_project_create_options(&files) {
    Ok(options) => options,
    Err(e) => {
      res.logs.push(error_log("Parse Compose Services", e));
      return Ok(res);
    }
  };

  // Parse extra args before writing the deploy record or creating
  // the Incus project.
  let build_extra_args = if stack.config.run_build {
    match split_args(
      "build_extra_args",
      &stack.config.build_extra_args,
    ) {
      Ok(args) => args,
      Err(e) => {
        res.logs.push(error_log("Compose Build", e));
        return Ok(res);
      }
    }
  } else {
    Vec::new()
  };
  let up_extra_args =
    match split_args("extra_args", &stack.config.extra_args)
      .and_then(translate_flags)
    {
      Ok(args) => args,
      Err(e) => {
        res.logs.push(error_log("Compose Up", e));
        return Ok(res);
      }
    };

  // The commands below use the Incus project.
  let takes_down = matches!(ownership, Ownership::Own(_));
  let record = match record::begin_deploy(
    &client,
    &project,
    files.clone(),
    version,
    &create_options,
  )
  .await
  {
    Ok(record) => record,
    Err(e) => {
      res.logs.push(error_log("Write Deploy Record", e));
      return Ok(res);
    }
  };

  let steps = async {
    if stack.config.run_build {
      let args = with_services(
        ["build".to_string()].into_iter().chain(build_extra_args),
        &services,
      );
      if !push(&mut res, run.step("Compose Build", &args).await) {
        return Ok(());
      }
    }

    // Before taking anything down, to minimize downtime.
    if stack.config.auto_pull {
      let args = pull_args(&services);
      if !push(&mut res, run.step("Compose Pull", &args).await) {
        return Ok(());
      }
    }

    if let Some(last) = &last {
      let files = if last.files.missing().is_empty() {
        &last.files
      } else {
        &files
      };
      let run = Run {
        project: &last.project,
        files,
        ..run.clone()
      };
      let log = run_down(&client, &run, last, &[], None, false).await;
      if !push(&mut res, log) {
        return Ok(());
      }
    }
    if stack.config.destroy_before_deploy && takes_down {
      // Only the given services: `down` of a service also takes down
      // the ones depending on it, which `up` doesn't bring back.
      let log = run_down(
        &client,
        &run,
        &record,
        &services,
        None,
        !services.is_empty(),
      )
      .await;
      if !push(&mut res, log) {
        return Ok(());
      }
    }

    let mut args = vec!["up".to_string(), "-d".to_string()];
    if stack.config.force_recreate {
      args.push("--recreate".to_string());
    }
    args.extend(up_extra_args);
    let args = with_services(args, &services);
    let mut log = run.step("Compose Up", &args).await;
    if !log.success && deploy.is_cancelled() {
      log.stderr.push_str("\n\n");
      log.stderr.push_str(CANCELLED_NOTE);
    }
    res.deployed = log.success;
    res.logs.push(log);
    anyhow::Ok(())
  };
  if let Err(e) = steps.await {
    res.logs.push(error_log("Compose Up", e));
  }

  if res.deployed
    && let Some(log) = run_deploy_hook(
      "Post Deploy",
      &stack.config.post_deploy,
      &run_directory,
      &replacers,
      deploy.cancel(),
    )
    .await
  {
    res.logs.push(log);
  }

  Ok(res)
}

pub async fn pull(
  ComposePull {
    mut stack,
    repo,
    services,
    git_token,
    registry_token: _,
    mut replacers,
    write_only,
  }: ComposePull,
  args: &Args,
) -> anyhow::Result<ComposePullResponse> {
  let mut res = ComposePullResponse::default();

  if !write_only && let Err(e) = check_stack(&stack) {
    res.logs.push(error_log("Check Stack", e));
    return Ok(res);
  }

  let Some(StackRun {
    run_directory,
    env_file_path,
    ..
  }) = prepare_stack(
    &mut stack,
    repo.as_ref(),
    git_token,
    &mut replacers,
    &mut res,
    args,
  )
  .await?
  else {
    return Ok(res);
  };

  for path in stack.all_tracked_file_paths() {
    if !run_directory.join(&path).exists() {
      res.missing_files.push(path);
    }
  }
  if log_missing_files(&res.missing_files, &mut res.logs)
    || write_only
  {
    return Ok(res);
  }

  let pull = async {
    let client = IncusClient::new()?;
    let project = stack.project_name(false);
    let files = compose_files(
      &stack,
      &run_directory,
      env_file_path.as_deref(),
    )?;
    let version = incus_compose_version().await?;
    let ownership = record::ownership(&client, &project).await?;
    let create_options = if matches!(ownership, Ownership::Missing) {
      load_project_create_options(&files)?
    } else {
      ProjectCreateOptions::default()
    };
    // `pull` uses the Incus project, to put the images in.
    let _record = record::begin_deploy(
      &client,
      &project,
      files.clone(),
      version,
      &create_options,
    )
    .await?;
    let run = Run {
      project: &project,
      files: &files,
      replacers: &replacers,
      cancel: None,
    };
    let log = run.step("Compose Pull", &pull_args(&services)).await;
    res.logs.push(log);
    anyhow::Ok(())
  };
  if let Err(e) = pull.await {
    res.logs.push(error_log("Compose Pull", e));
  }

  Ok(res)
}

/// Loads and merges top-level `x-incus` project config and
/// `x-incus-compose` network driver from the compose files and any
/// automatic `*.incus.*` override files, in the same order as
/// incus-compose (`cmd/incus-compose/main.go`).
///
/// `incus-compose config` omits top-level `x-incus`/`x-incus-compose`
/// extensions from its rendered output, so we read the files directly.
fn load_project_create_options(
  files: &ComposeFiles,
) -> anyhow::Result<ProjectCreateOptions> {
  let overrides = incus_override_files(files);
  let mut merged = ProjectCreateOptions::default();
  for path in files.files.iter().chain(&overrides) {
    let contents =
      std::fs::read_to_string(path).with_context(|| {
        format!("Failed to read compose file {path:?}")
      })?;
    let parsed = parse_project_create_options(&contents)
      .with_context(|| format!("In compose file {path:?}"))?;
    merged.x_incus.extend(parsed.x_incus);
    if parsed.network_driver.is_some() {
      merged.network_driver = parsed.network_driver;
    }
  }
  Ok(merged)
}

/// Extracts the top-level `x-incus` project config and
/// `x-incus-compose` network driver from a compose YAML file,
/// matching incus-compose's `project.Load`.
fn parse_project_create_options(
  raw_config: &str,
) -> anyhow::Result<ProjectCreateOptions> {
  #[derive(serde::Deserialize, Default)]
  struct ComposeExtensions {
    #[serde(default, rename = "x-incus")]
    x_incus: HashMap<String, serde_yaml_ng::Value>,
    #[serde(default, rename = "x-incus-compose")]
    x_incus_compose: Option<XIncusCompose>,
  }
  #[derive(serde::Deserialize, Default)]
  struct XIncusCompose {
    #[serde(default)]
    network: Option<XIncusComposeNetwork>,
    #[serde(default, rename = "network-driver")]
    network_driver: Option<String>,
  }
  #[derive(serde::Deserialize, Default)]
  struct XIncusComposeNetwork {
    #[serde(default)]
    driver: Option<String>,
  }

  let ext = serde_yaml_ng::from_str::<ComposeExtensions>(raw_config)
    .context("Failed to parse Incus compose extensions")?;
  let mut x_incus = HashMap::with_capacity(ext.x_incus.len());
  for (key, value) in ext.x_incus {
    let string_value = match value {
      serde_yaml_ng::Value::String(s) => s,
      serde_yaml_ng::Value::Bool(b) => b.to_string(),
      serde_yaml_ng::Value::Number(n) => n.to_string(),
      serde_yaml_ng::Value::Null => String::new(),
      other => {
        return Err(anyhow!(
          "Invalid x-incus project config value for {key:?}: expected scalar, got {other:?}"
        ));
      }
    };
    x_incus.insert(key, string_value);
  }
  let network_driver = ext.x_incus_compose.and_then(|ic| {
    ic.network
      .and_then(|n| n.driver)
      .filter(|d| !d.is_empty())
      .or_else(|| ic.network_driver.filter(|d| !d.is_empty()))
  });
  Ok(ProjectCreateOptions {
    x_incus,
    network_driver,
  })
}

/// What a Stack sets which isn't supported on Incus yet. Ignoring it
/// would deploy something else than it says.
fn check_stack(stack: &Stack) -> anyhow::Result<()> {
  if !stack.config.registry_provider.is_empty()
    && !stack.config.registry_account.is_empty()
  {
    return Err(anyhow!(
      "A registry account is not supported yet on an Incus Server. Remove it from the Stack, and add the registry on the host with 'incus remote add --protocol oci'."
    ));
  }
  let wrapper = komodo_client::parsers::parse_multiline_command(
    &stack.config.compose_cmd_wrapper,
  );
  if !wrapper.is_empty() {
    return Err(anyhow!(
      "The compose command wrapper is not supported yet on an Incus Server. Remove it from the Stack."
    ));
  }
  Ok(())
}

fn compose_files(
  stack: &Stack,
  run_directory: &Path,
  env_file_path: Option<&str>,
) -> anyhow::Result<ComposeFiles> {
  // Drops any '/./' in the path.
  let absolute = |path: &str| {
    let path = run_directory
      .join(path)
      .components()
      .collect::<PathBuf>()
      .to_string_lossy()
      .into_owned();
    if path.contains(',') {
      Err(anyhow!(
        "The path {path:?} has a comma, which incus-compose takes for two paths"
      ))
    } else {
      Ok(path)
    }
  };
  let files = stack
    .compose_file_paths()
    .iter()
    .map(|path| absolute(path))
    .collect::<anyhow::Result<Vec<_>>>()?;
  // The one Komodo writes comes last, for the highest priority.
  let env_files = stack
    .config
    .additional_env_files
    .iter()
    .map(|file| file.path.as_str())
    .filter(|path| Some(*path) != env_file_path)
    .chain(env_file_path)
    .map(absolute)
    .collect::<anyhow::Result<Vec<_>>>()?;
  let directory = files
    .first()
    .and_then(|file| Path::new(file).parent())
    .context("The Stack has no compose file")?
    .to_string_lossy()
    .into_owned();
  Ok(ComposeFiles {
    directory,
    files,
    env_files,
  })
}

/// The `compose.incus.yaml` next to each `compose.yaml`, which
/// incus-compose merges without being told to.
fn incus_override_files(files: &ComposeFiles) -> Vec<String> {
  files
    .files
    .iter()
    .filter_map(|file| {
      let path = Path::new(file);
      let stem = path.file_stem()?.to_str()?;
      let ext = path.extension()?.to_str()?;
      let path = path.with_file_name(format!("{stem}.incus.{ext}"));
      path.exists().then(|| path.to_string_lossy().into_owned())
    })
    .filter(|path| !files.files.contains(path))
    .collect()
}

// ===========
//  LIFECYCLE
// ===========

/// Core sends only the project and a docker compose command. The
/// files incus-compose needs come from the deploy record.
pub async fn execute(
  ComposeExecution { project, command }: ComposeExecution,
) -> Log {
  const STAGE: &str = "Compose Command";
  match execute_inner(&project, &command).await {
    Ok(mut log) => {
      log.stage = STAGE.to_string();
      log
    }
    Err(e) => error_log(STAGE, e),
  }
}

async fn execute_inner(
  project: &str,
  command: &str,
) -> anyhow::Result<Log> {
  let Lifecycle {
    command,
    timeout,
    services,
  } = Lifecycle::parse(command)?;
  let client = IncusClient::new()?;
  let record = match record::ownership(&client, project).await? {
    Ownership::Own(record) => record,
    Ownership::Missing if command == "down" => {
      // Removed outside of Komodo, or never deployed. incus-compose
      // would create the project to take it down.
      record::forget(project)?;
      return Ok(Log::simple(
        "",
        format!(
          "Project '{project}' is not in Incus. Nothing to do."
        ),
      ));
    }
    Ownership::Missing => {
      return Err(anyhow!(
        "Project '{project}' is not in Incus. Deploy the Stack first."
      ));
    }
  };
  let missing = record.files.missing();
  if !missing.is_empty() {
    return Err(anyhow!(
      "The files project '{project}' was deployed from are gone: {}. incus-compose needs them. Deploy the Stack again, then retry.",
      missing.join(", ")
    ));
  }

  let run = Run {
    project,
    files: &record.files,
    replacers: &[],
    cancel: None,
  };
  if command == "down" {
    return Ok(
      run_down(&client, &run, &record, &services, timeout, false)
        .await,
    );
  }
  let mut args = vec![command.to_string()];
  args.extend(timeout_args(timeout));
  let mut log = run.step("", &with_services(args, &services)).await;
  // Containers of services which aren't in the files any more are
  // not seen by incus-compose.
  if command == "stop" && log.success {
    let not_stopped =
      remaining(&client, &record, &services, false, |instance| {
        instance.status != "Stopped" || instance.status_code != 102
      })
      .await;
    fail_if_remaining(
      &mut log,
      not_stopped,
      "instances",
      "not stopped",
    );
  }
  Ok(log)
}

/// The commands Core builds (`bin/core/src/stack/execute.rs`).
#[derive(Debug, PartialEq)]
struct Lifecycle {
  command: &'static str,
  timeout: Option<u32>,
  services: Vec<String>,
}

impl Lifecycle {
  /// Anything else than what Core builds is refused, rather than
  /// passed on to mean something else.
  fn parse(command: &str) -> anyhow::Result<Lifecycle> {
    let refused =
      || anyhow!("Unsupported compose command on Incus: {command:?}");
    let mut words =
      shlex::split(command).with_context(refused)?.into_iter();
    let name = words.next().with_context(refused)?;
    let command =
      ["start", "stop", "restart", "pause", "unpause", "down"]
        .into_iter()
        .find(|command| *command == name)
        .with_context(refused)?;
    let mut timeout = None;
    let mut services = Vec::new();
    while let Some(word) = words.next() {
      match word.as_str() {
        "--timeout" if matches!(command, "stop" | "down") => {
          timeout = Some(
            words
              .next()
              .and_then(|seconds| seconds.parse().ok())
              .with_context(refused)?,
          );
        }
        // Always done: see [run_down].
        "--remove-orphans" if command == "down" => {}
        "--" => {
          services = words.by_ref().collect();
          if services.is_empty() {
            return Err(refused());
          }
        }
        _ => return Err(refused()),
      }
    }
    Ok(Lifecycle {
      command,
      timeout,
      services,
    })
  }
}

/// Takes down the given services, or the whole project: its
/// containers and networks, not its volumes.
///
/// Without services, also the containers of services which aren't in
/// the files any more: `docker compose -p NAME down` goes by the
/// containers there are.
async fn run_down(
  client: &IncusClient,
  run: &Run<'_>,
  record: &DeployRecord,
  services: &[String],
  timeout: Option<u32>,
  // Leave the services depending on the given ones.
  no_deps: bool,
) -> Log {
  let mut args = vec!["down".to_string()];
  args.extend(timeout_args(timeout));
  if services.is_empty() {
    args.push("--remove-orphans".to_string());
  } else if no_deps {
    args.push("--no-deps".to_string());
    args.push("--no-networks".to_string());
  }
  let mut log = run
    .step("Compose Down", &with_services(args, services))
    .await;
  // It exits 0 also when it couldn't delete one.
  if log.success {
    let mut left = remaining(
      client,
      record,
      services,
      services.is_empty(),
      |_| true,
    )
    .await;
    if services.is_empty() {
      left = match (left, remove_temporary(client, record).await) {
        (Ok(mut left), Ok(temporary)) => {
          left.extend(temporary);
          Ok(left)
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
      };
    }
    fail_if_remaining(&mut log, left, "instances", "still there");
    if services.is_empty() {
      let left_networks = remaining_networks(client, record).await;
      fail_if_remaining(
        &mut log,
        left_networks,
        "networks",
        "still there",
      );
    }
  }
  log
}

/// Removes what a cancelled `up` left in the project, and returns
/// what couldn't be removed.
async fn remove_temporary(
  client: &IncusClient,
  record: &DeployRecord,
) -> anyhow::Result<Vec<String>> {
  let project = &record.incus_project;
  let mut left = Vec::new();
  for instance in client.instances(project).await? {
    if !is_temporary(&instance) {
      continue;
    }
    if let Err(e) =
      client.delete_instance(project, &instance.name).await
    {
      left.push(format!("{} ({e:#})", instance.name));
    }
  }
  Ok(left)
}

/// The containers of the services (all, if empty) which match.
/// When `include_oneoff` is true (full destroy), one-off instances
/// are included so none can be left behind silently.
async fn remaining(
  client: &IncusClient,
  record: &DeployRecord,
  services: &[String],
  include_oneoff: bool,
  matches: impl Fn(&IncusInstance) -> bool,
) -> anyhow::Result<Vec<String>> {
  Ok(
    client
      .instances(&record.incus_project)
      .await?
      .into_iter()
      .filter(|instance| {
        let skipped = if include_oneoff {
          is_sidecar(instance) || is_temporary(instance)
        } else {
          is_helper(instance)
        };
        !skipped
          && matches(instance)
          && (services.is_empty()
            || service_of(instance).is_some_and(|service| {
              services.iter().any(|s| s == service)
            }))
      })
      .map(|instance| instance.name)
      .collect(),
  )
}

/// The managed networks of the project that are still present after a
/// full destroy.
async fn remaining_networks(
  client: &IncusClient,
  record: &DeployRecord,
) -> anyhow::Result<Vec<String>> {
  let mut names = client
    .networks(&record.incus_project)
    .await?
    .into_iter()
    .filter(|network| is_project_network(network, &record.project))
    .map(|network| network.name)
    .collect::<Vec<_>>();
  names.sort();
  Ok(names)
}

fn fail_if_remaining(
  log: &mut Log,
  remaining: anyhow::Result<Vec<String>>,
  kind: &str,
  what: &str,
) {
  let error = match remaining {
    Ok(names) if names.is_empty() => return,
    Ok(names) => format!(
      "incus-compose reported success, but these {kind} are {what}: {}",
      names.join(", ")
    ),
    Err(e) => format!("Failed to check the result | {e:#}"),
  };
  log.success = false;
  if !log.stderr.is_empty() {
    log.stderr.push_str("\n\n");
  }
  log.stderr.push_str(&error);
}

// =============
//  THE COMMAND
// =============

/// How incus-compose is run for a project.
#[derive(Clone)]
struct Run<'a> {
  project: &'a str,
  files: &'a ComposeFiles,
  replacers: &'a [(String, String)],
  cancel: Option<CancellationToken>,
}

impl Run<'_> {
  async fn step(&self, stage: &str, args: &[impl AsRef<str>]) -> Log {
    self.run(stage, args, self.replacers).await
  }

  /// The caller has to sanitize the log.
  async fn unsanitized(
    &self,
    stage: &str,
    args: &[impl AsRef<str>],
  ) -> Log {
    self.run(stage, args, &[]).await
  }

  async fn run(
    &self,
    stage: &str,
    args: &[impl AsRef<str>],
    replacers: &[(String, String)],
  ) -> Log {
    let env = environment();
    run_komodo_command_with_sanitization(
      stage,
      self.command(args),
      CommandOptions::default()
        .path(Path::new(&self.files.directory))
        .cancel(self.cancel.clone())
        .env(&env),
      // Not in a shell: nothing in it is expanded.
      KomodoCommandMode::Standard,
      replacers,
    )
    .await
    // Only None for an empty command.
    .unwrap_or_else(|| {
      Log::error(stage, String::from("The command is empty"))
    })
  }

  fn command(&self, args: &[impl AsRef<str>]) -> String {
    let mut words = vec![
      config().incus_compose_path.as_str(),
      "-p",
      self.project,
      "-P",
      &self.files.directory,
    ];
    for file in &self.files.files {
      words.extend(["-f", file]);
    }
    for file in &self.files.env_files {
      words.extend(["--env-file", file]);
    }
    words.extend(args.iter().map(AsRef::as_ref));
    words
      .into_iter()
      .map(|word| escape(word.into()))
      .collect::<Vec<_>>()
      .join(" ")
  }
}

fn environment() -> Vec<(String, String)> {
  let config = config();
  let mut env = vec![
    // The Incus the REST API reads from. Otherwise it is the default
    // remote of the user, which can be another host.
    ("INCUS_REMOTE", String::from("local")),
    ("INCUS_SOCKET", config.incus_socket.display().to_string()),
    ("INCUS_COMPOSE_ANSI", String::from("never")),
    ("INCUS_COMPOSE_PROGRESS", String::from("plain")),
  ];
  if !config.incus_sidecar_url.is_empty() {
    for key in
      ["INCUS_COMPOSE_HEALTHD_INCUS", "INCUS_COMPOSE_DNS_INCUS"]
    {
      env.push((key, config.incus_sidecar_url.clone()));
    }
  }
  if !config.incus_helper_version.is_empty() {
    for (key, image) in [
      ("INCUS_COMPOSE_HEALTHD_IMAGE", "ic-healthd"),
      ("INCUS_COMPOSE_DNS_IMAGE", "ic-dns"),
      ("INCUS_COMPOSE_SLEEP_IMAGE", "ic-sleep"),
    ] {
      env.push((
        key,
        helper_image(image, &config.incus_helper_version),
      ));
    }
  }
  env
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect()
}

fn pull_args(services: &[String]) -> Vec<String> {
  with_services(
    ["pull", "--ignore-buildable"].map(str::to_string),
    services,
  )
}

/// `--` so a service beginning with `-` is not parsed as a flag.
fn with_services(
  args: impl IntoIterator<Item = String>,
  services: &[String],
) -> Vec<String> {
  let mut args = args.into_iter().collect::<Vec<_>>();
  if !services.is_empty() {
    args.push("--".to_string());
    args.extend(services.iter().cloned());
  }
  args
}

/// incus-compose takes a duration, not a number of seconds.
fn timeout_args(timeout: Option<u32>) -> Vec<String> {
  match timeout {
    Some(seconds) => {
      vec!["--timeout".to_string(), format!("{seconds}s")]
    }
    None => Vec::new(),
  }
}

fn split_args(
  field: &str,
  args: &[String],
) -> anyhow::Result<Vec<String>> {
  let args = args.join(" ");
  shlex::split(&args)
    .with_context(|| format!("Invalid quoting in {field}"))
}

/// The `docker compose up` flags which incus-compose has under
/// another name. It refuses the ones it doesn't have itself.
fn translate_flags(args: Vec<String>) -> anyhow::Result<Vec<String>> {
  let seconds = |value: &str| {
    if value.bytes().all(|b| b.is_ascii_digit()) {
      format!("{value}s")
    } else {
      value.to_string()
    }
  };
  let mut res = Vec::with_capacity(args.len());
  let mut args = args.into_iter();
  while let Some(arg) = args.next() {
    match arg.as_str() {
      "--force-recreate" => res.push("--recreate".to_string()),
      "-t" | "--timeout" => {
        let value = args
          .next()
          .with_context(|| format!("{arg} needs a value"))?;
        res.push("--timeout".to_string());
        res.push(seconds(&value));
      }
      _ => match arg.strip_prefix("--timeout=") {
        Some(value) => {
          res.push(format!("--timeout={}", seconds(value)))
        }
        None => res.push(arg),
      },
    }
  }
  Ok(res)
}

fn error_log(stage: &str, e: anyhow::Error) -> Log {
  Log::error(stage, format_serror(&e.into()))
}

/// Pushes the log, and returns whether to go on.
fn push(res: &mut DeployStackResponse, log: Log) -> bool {
  let success = log.success;
  res.logs.push(log);
  success
}

#[cfg(test)]
mod tests {
  use komodo_client::entities::stack::{
    AdditionalEnvFile, StackConfig,
  };

  use super::*;

  fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
  }

  #[test]
  fn the_commands_core_builds_are_parsed() {
    let parse = |command| Lifecycle::parse(command);
    let lifecycle = |command, timeout, services| Lifecycle {
      command,
      timeout,
      services: strings(services),
    };
    for (command, expected) in [
      ("start", lifecycle("start", None, &[])),
      ("restart -- web", lifecycle("restart", None, &["web"])),
      ("pause", lifecycle("pause", None, &[])),
      ("unpause", lifecycle("unpause", None, &[])),
      (
        "stop --timeout 10 -- web 'my db'",
        lifecycle("stop", Some(10), &["web", "my db"]),
      ),
      ("down --remove-orphans", lifecycle("down", None, &[])),
      (
        "down --timeout 5 --remove-orphans -- --volumes",
        // A service of that name, not the flag.
        lifecycle("down", Some(5), &["--volumes"]),
      ),
    ] {
      assert_eq!(parse(command).unwrap(), expected);
    }
    for command in [
      "",
      "down --volumes",
      "down --project",
      "down --timeout -1",
      "down --timeout",
      "down web",
      "start --timeout 5",
      "stop --remove-orphans",
      "exec web sh",
      "down --",
      "down 'web",
    ] {
      parse(command).unwrap_err();
    }
  }

  #[test]
  fn docker_compose_flags_are_translated() {
    let translate = |args: &[&str]| {
      translate_flags(
        split_args("extra_args", &strings(args)).unwrap(),
      )
      .unwrap()
    };
    assert_eq!(
      translate(&[
        "--force-recreate",
        "--timeout 10",
        "--timeout=1m30s",
        "-t 5",
        "--remove-orphans",
        "--scale 'web=2'",
      ]),
      [
        "--recreate",
        "--timeout",
        "10s",
        "--timeout=1m30s",
        "--timeout",
        "5s",
        "--remove-orphans",
        "--scale",
        "web=2",
      ]
    );
    translate_flags(strings(&["--timeout"])).unwrap_err();
    let e = split_args("extra_args", &strings(&["'secret-val"]))
      .unwrap_err();
    assert!(e.to_string().contains("extra_args"), "{e}");
    assert!(!e.to_string().contains("secret-val"), "{e}");
    let e =
      split_args("build_extra_args", &strings(&["'build-secret"]))
        .unwrap_err();
    assert!(e.to_string().contains("build_extra_args"), "{e}");
    assert!(!e.to_string().contains("build-secret"), "{e}");
    assert_eq!(timeout_args(Some(10)), ["--timeout", "10s"]);
  }

  #[test]
  fn the_command_names_every_file() {
    let stack = Stack {
      config: StackConfig {
        file_paths: strings(&["./sub/compose.yaml", "it's.yaml"]),
        additional_env_files: vec![
          AdditionalEnvFile {
            path: String::from("extra.env"),
            track: true,
          },
          // Komodo's own is listed once, last.
          AdditionalEnvFile {
            path: String::from(".env"),
            track: true,
          },
        ],
        ..Default::default()
      },
      ..Default::default()
    };
    let files =
      compose_files(&stack, Path::new("/stacks/app"), Some(".env"))
        .unwrap();
    let run = Run {
      project: "my_app",
      files: &files,
      replacers: &[],
      cancel: None,
    };
    assert_eq!(
      run.command(&with_services(
        strings(&["up", "-d"]),
        &strings(&["$(web)"])
      )),
      "incus-compose -p my_app -P /stacks/app/sub \
       -f /stacks/app/sub/compose.yaml -f '/stacks/app/it'\\''s.yaml' \
       --env-file /stacks/app/extra.env --env-file /stacks/app/.env \
       up -d -- '$(web)'"
    );
  }

  #[test]
  fn paths_with_a_comma_are_refused() {
    let stack = Stack {
      config: StackConfig {
        file_paths: strings(&["a,b.yaml"]),
        ..Default::default()
      },
      ..Default::default()
    };
    compose_files(&stack, Path::new("/stacks/app"), None)
      .unwrap_err();
  }

  #[test]
  fn unsupported_stack_settings_are_refused() {
    let check = |config| {
      check_stack(&Stack {
        config,
        ..Default::default()
      })
    };
    check(StackConfig::default()).unwrap();
    // Without an account there is no login to leave out.
    check(StackConfig {
      registry_provider: String::from("ghcr.io"),
      ..Default::default()
    })
    .unwrap();
    let e = check(StackConfig {
      registry_provider: String::from("ghcr.io"),
      registry_account: String::from("me"),
      ..Default::default()
    })
    .unwrap_err();
    assert!(e.to_string().contains("registry account"), "{e}");
    let e = check(StackConfig {
      compose_cmd_wrapper: String::from("sops [[COMPOSE_COMMAND]]"),
      ..Default::default()
    })
    .unwrap_err();
    assert!(e.to_string().contains("wrapper"), "{e}");
  }

  #[test]
  fn instances_left_behind_fail_the_log() {
    let mut log = Log::simple("Compose Down", String::from("done"));
    fail_if_remaining(
      &mut log,
      Ok(Vec::new()),
      "instances",
      "still there",
    );
    assert!(log.success);
    fail_if_remaining(
      &mut log,
      Ok(strings(&["web-1"])),
      "instances",
      "still there",
    );
    assert!(!log.success);
    let first = log.stderr.clone();
    assert!(first.starts_with("incus-compose reported success"));
    assert!(first.ends_with("still there: web-1"));
    fail_if_remaining(
      &mut log,
      Err(anyhow!("it broke")),
      "instances",
      "still there",
    );
    assert_eq!(
      log.stderr,
      format!("{first}\n\nFailed to check the result | it broke")
    );
  }

  /// The Incus of the config, never the user's default remote.
  #[test]
  fn the_cli_uses_the_configured_incus() {
    let env = environment();
    for pair in [
      ("INCUS_REMOTE", "local"),
      ("INCUS_SOCKET", "/var/lib/incus/unix.socket"),
    ] {
      assert!(
        env.iter().any(|(k, v)| (k.as_str(), v.as_str()) == pair)
      );
    }
  }
}
