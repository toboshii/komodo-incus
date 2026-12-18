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
  all_logs_success, random_string,
  stack::Stack,
  update::{Log, file_contents_stage},
};
use periphery_client::api::{DeployStackResponse, compose::*};
use shell_escape::unix::escape;
use tokio_util::sync::CancellationToken;
use tracing::warn;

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
  record::{self, ComposeFiles, DeployRecord, Ownership},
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

  // Parse extra args before checking compose options, writing the
  // deploy record, or creating the Incus project.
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

  if let Err(e) = check_compose_files(&files) {
    res.logs.push(error_log("Parse Compose Services", e));
    return Ok(res);
  }

  // The commands below use the Incus project.
  let takes_down = matches!(ownership, Ownership::Own(_));
  let record = match record::begin_deploy(
    &client,
    &project,
    files.clone(),
    version,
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
    let _ownership = record::ownership(&client, &project).await?;
    check_compose_files(&files)?;
    // `pull` uses the Incus project, to put the images in.
    let _record =
      record::begin_deploy(&client, &project, files.clone(), version)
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

pub async fn run(
  ComposeRun {
    mut stack,
    repo,
    git_token,
    registry_token: _,
    mut replacers,
    service,
    command,
    no_tty,
    no_deps,
    detach,
    service_ports,
    env,
    workdir,
    user,
    entrypoint,
    pull,
  }: ComposeRun,
  args: &Args,
) -> anyhow::Result<Log> {
  // Validate flags, service, stack settings and env before writing
  // files or touching Incus.
  let run_args = match build_run_args(&RunFlags {
    service: &service,
    command: command.as_deref(),
    no_tty: no_tty.unwrap_or_default(),
    no_deps: no_deps.unwrap_or_default(),
    detach: detach.unwrap_or_default(),
    service_ports: service_ports.unwrap_or_default(),
    workdir: workdir.as_deref(),
    user: user.as_deref(),
    entrypoint: entrypoint.as_deref(),
  }) {
    Ok(args) => args,
    Err(e) => return Ok(error_log("Compose Run", e)),
  };

  if let Err(e) = check_stack(&stack) {
    return Ok(error_log("Check Stack", e));
  }

  let env_override_yaml = match env.filter(|env| !env.is_empty()) {
    Some(env) => match run_env_override_yaml(&service, &env) {
      Ok(yaml) => Some(yaml),
      Err(e) => return Ok(error_log("Write Run Env", e)),
    },
    None => None,
  };

  let mut res = ComposeRunResponse::default();
  let stack_run = prepare_stack(
    &mut stack,
    repo.as_ref(),
    git_token,
    &mut replacers,
    &mut res,
    args,
  )
  .await?;

  // Eg. the repo pull failed. Never run against a stale checkout.
  let Some(StackRun {
    run_directory,
    env_file_path,
    ..
  }) = stack_run.filter(|_| all_logs_success(&res.logs))
  else {
    let failed = res
      .logs
      .iter()
      .filter(|log| !log.success)
      .map(|log| format!("[{}]\n{}", log.stage, log.stderr))
      .collect::<Vec<_>>()
      .join("\n\n");
    return Ok(Log::error(
      "Write Stack",
      format!(
        "Failed to write Stack before compose run. The command was not run.\n\n{failed}"
      ),
    ));
  };

  let project = stack.project_name(true);
  let setup = async {
    let client = IncusClient::new()?;
    let files = compose_files(
      &stack,
      &run_directory,
      env_file_path.as_deref(),
    )?;
    let version = incus_compose_version().await?;
    let _ownership = record::ownership(&client, &project).await?;
    check_compose_files(&files)?;
    // `run` (and `pull`) create a missing Incus project.
    let _record =
      record::begin_deploy(&client, &project, files.clone(), version)
        .await?;
    anyhow::Ok(files)
  };
  let files = match setup.await {
    Ok(files) => files,
    Err(e) => return Ok(error_log("Check Incus Project", e)),
  };

  if pull.unwrap_or_default() {
    let pull_run = Run {
      project: &project,
      files: &files,
      replacers: &replacers,
      cancel: None,
    };
    let pull_log = pull_run
      .step(
        "Compose Pull",
        &pull_args(std::slice::from_ref(&service)),
      )
      .await;
    if !pull_log.success {
      return Ok(pull_log);
    }
  }

  let mut run_files = files;
  // Written to a 0600 file inside a 0700 temp dir and passed as an
  // extra `-f` so no secret ever appears in argv (`ps`) or logs.
  // Its Drop impl guarantees removal on success, failure, and cancel.
  let override_file = match env_override_yaml {
    Some(yaml) => match RunEnvOverrideFile::write(yaml).await {
      Ok(file) => {
        run_files.files.push(file.path_string());
        Some(file)
      }
      Err(e) => return Ok(error_log("Write Run Env", e)),
    },
    None => None,
  };

  let runner = Run {
    project: &project,
    files: &run_files,
    replacers: &replacers,
    cancel: None,
  };
  let log = runner.step("Compose Run", &run_args).await;

  if let Some(override_file) = override_file {
    override_file.remove().await;
  }

  Ok(log)
}

struct RunFlags<'a> {
  service: &'a str,
  command: Option<&'a [String]>,
  no_tty: bool,
  no_deps: bool,
  detach: bool,
  service_ports: bool,
  workdir: Option<&'a str>,
  user: Option<&'a str>,
  entrypoint: Option<&'a str>,
}

/// Builds the `incus-compose run` arguments. Refuses `--rm` with
/// `-d` / `--detach` (incus-compose cannot reclaim a detached
/// one-off) and an empty service name.
fn build_run_args(
  flags: &RunFlags<'_>,
) -> anyhow::Result<Vec<String>> {
  if flags.detach {
    return Err(anyhow!(
      "Detached one-off runs (-d / --detach) cannot be used with --rm on an Incus Server. Drop detach and retry."
    ));
  }
  if flags.service.is_empty() {
    return Err(anyhow!(
      "Service name is required for a one-off run."
    ));
  }
  let mut args = vec![String::from("run"), String::from("--rm")];
  if flags.no_tty {
    args.push(String::from("--no-tty"));
  }
  if flags.no_deps {
    args.push(String::from("--no-deps"));
  }
  if flags.service_ports {
    args.push(String::from("--service-ports"));
  }
  if let Some(dir) = flags.workdir {
    args.push(String::from("--workdir"));
    args.push(dir.to_string());
  }
  if let Some(user) = flags.user {
    args.push(String::from("--user"));
    args.push(user.to_string());
  }
  if let Some(entrypoint) = flags.entrypoint {
    args.push(String::from("--entrypoint"));
    args.push(entrypoint.to_string());
  }
  args.push(String::from("--"));
  args.push(flags.service.to_string());
  if let Some(command) = flags.command {
    args.extend(command.iter().cloned());
  }
  Ok(args)
}

/// A temporary compose override file carrying a one-off run's
/// `environment` values in a 0700 directory with mode 0600.
///
/// Removed asynchronously on normal completion via [`Self::remove`],
/// and synchronously in [`Drop`] on early return, error, or cancel.
struct RunEnvOverrideFile {
  dir: Option<PathBuf>,
}

impl RunEnvOverrideFile {
  const FILE_NAME: &str = "run-env.yaml";

  async fn write(contents: String) -> anyhow::Result<Self> {
    Self::write_in(&std::env::temp_dir(), contents).await
  }

  async fn write_in(
    base_dir: &Path,
    contents: String,
  ) -> anyhow::Result<Self> {
    let dir = base_dir
      .join(format!("komodo-incus-run-env-{}", random_string(16)));
    let path = dir.join(Self::FILE_NAME);
    if path.to_string_lossy().contains(',') {
      return Err(anyhow!(
        "The temporary run env path {:?} has a comma, which incus-compose takes for two paths",
        path
      ));
    }
    tokio::fs::create_dir_all(&dir).await.with_context(|| {
      format!("Failed to create run env directory {dir:?}")
    })?;
    let file = RunEnvOverrideFile { dir: Some(dir) };
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      tokio::fs::set_permissions(
        file.dir.as_ref().expect("dir just set"),
        std::fs::Permissions::from_mode(0o700),
      )
      .await
      .context("Failed to set run env directory permissions")?;
    }
    mogh_secret_file::write_async(&path, contents)
      .await
      .context("Failed to write run env override file")?;
    Ok(file)
  }

  fn path(&self) -> PathBuf {
    self
      .dir
      .as_ref()
      .expect("RunEnvOverrideFile already removed")
      .join(Self::FILE_NAME)
  }

  fn path_string(&self) -> String {
    self.path().to_string_lossy().into_owned()
  }

  async fn remove(mut self) {
    if let Some(dir) = self.dir.take()
      && let Err(e) = tokio::fs::remove_dir_all(&dir).await
    {
      warn!("Failed to clean up run env directory {dir:?} | {e:?}");
    }
  }
}

impl Drop for RunEnvOverrideFile {
  fn drop(&mut self) {
    if let Some(dir) = self.dir.take()
      && let Err(e) = std::fs::remove_dir_all(&dir)
    {
      warn!("Failed to clean up run env directory {dir:?} | {e:?}");
    }
  }
}

/// Builds the temporary compose override YAML for a one-off run's
/// `env`. Keys are validated and sorted; every `$` in values (and
/// service name) is escaped as `$$` so compose-go passes each value
/// literally without interpolating from `.env` or the host env.
fn run_env_override_yaml(
  service: &str,
  env: &HashMap<String, String>,
) -> anyhow::Result<String> {
  if service.is_empty() {
    return Err(anyhow!(
      "Service name is required for a one-off run."
    ));
  }
  let mut entries = env.iter().collect::<Vec<_>>();
  entries.sort_by(|(a, _), (b, _)| a.cmp(b));

  let mut env_map = serde_yaml_ng::Mapping::new();
  for (key, value) in entries {
    if key.is_empty()
      || !key.chars().all(|c| {
        c.is_alphanumeric()
          || matches!(c, '_' | '.' | '-' | '[' | ']')
      })
    {
      return Err(anyhow!(
        "Invalid run env variable name {key:?}. Only letters, numbers and _ . - [ ] are allowed."
      ));
    }
    env_map.insert(
      serde_yaml_ng::Value::String(key.clone()),
      serde_yaml_ng::Value::String(value.replace('$', "$$")),
    );
  }

  let mut service_map = serde_yaml_ng::Mapping::new();
  service_map.insert(
    serde_yaml_ng::Value::String(String::from("environment")),
    serde_yaml_ng::Value::Mapping(env_map),
  );

  let mut services_map = serde_yaml_ng::Mapping::new();
  services_map.insert(
    serde_yaml_ng::Value::String(service.replace('$', "$$")),
    serde_yaml_ng::Value::Mapping(service_map),
  );

  let mut root = serde_yaml_ng::Mapping::new();
  root.insert(
    serde_yaml_ng::Value::String(String::from("services")),
    serde_yaml_ng::Value::Mapping(services_map),
  );

  serde_yaml_ng::to_string(&serde_yaml_ng::Value::Mapping(root))
    .context("Failed to serialize run env override YAML")
}

/// Checks the Stack's compose files, automatic `*.incus.*` override
/// files, and the incus-compose config directory's `local_pre.yaml` /
/// `local_post.yaml` (`project/project.go`) with a real YAML parser.
///
/// Refuses any file that sets top-level `x-incus` (unless empty) or
/// `x-incus-compose` network driver settings (`network.driver` or
/// `network-driver`), in any case of the keys, after resolving YAML
/// aliases and merge keys. Fails closed when unsure, naming only the
/// file and key (never a value).
fn check_compose_files(files: &ComposeFiles) -> anyhow::Result<()> {
  let config_dir = incus_compose_config_dir();
  check_compose_files_with(files, config_dir.as_deref())
}

fn incus_compose_config_dir() -> Option<PathBuf> {
  #[cfg(test)]
  let config_dir = super::fake::incus_compose_config_dir()
    .or_else(|| std::env::var_os("INCUS_COMPOSE_CONFIG_DIR"));
  #[cfg(not(test))]
  let config_dir = std::env::var_os("INCUS_COMPOSE_CONFIG_DIR");
  incus_compose_config_dir_from(
    config_dir,
    std::env::var_os("XDG_CONFIG_HOME"),
    std::env::var_os("HOME"),
  )
}

fn incus_compose_config_dir_from(
  config_dir: Option<std::ffi::OsString>,
  xdg_config_home: Option<std::ffi::OsString>,
  home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
  if let Some(dir) = config_dir
    && !dir.is_empty()
  {
    return Some(PathBuf::from(dir));
  }
  if let Some(dir) = xdg_config_home
    && !dir.is_empty()
  {
    return Some(PathBuf::from(dir).join("incus-compose"));
  }
  home
    .filter(|h| !h.is_empty())
    .map(|h| PathBuf::from(h).join(".config").join("incus-compose"))
}

fn config_dir_override_files(config_dir: &Path) -> Vec<String> {
  ["local_pre.yaml", "local_post.yaml"]
    .into_iter()
    .map(|name| config_dir.join(name))
    .filter(|path| path.exists())
    .map(|path| path.to_string_lossy().into_owned())
    .collect()
}

fn check_compose_files_with(
  files: &ComposeFiles,
  config_dir: Option<&Path>,
) -> anyhow::Result<()> {
  if let Some(dir) = config_dir {
    for path in config_dir_override_files(dir) {
      let contents =
        std::fs::read_to_string(&path).with_context(|| {
          format!("Failed to read incus-compose config file {path:?}")
        })?;
      check_compose_yaml(&path, &contents)?;
    }
  }

  let overrides = incus_override_files(files);
  for path in files.files.iter().chain(&overrides) {
    let contents =
      std::fs::read_to_string(path).with_context(|| {
        format!("Failed to read compose file {path:?}")
      })?;
    check_compose_yaml(path, &contents)?;
  }

  Ok(())
}

fn check_compose_yaml(
  path: &str,
  raw_config: &str,
) -> anyhow::Result<()> {
  use serde::Deserialize;

  let raw_config =
    raw_config.strip_prefix('\u{feff}').unwrap_or(raw_config);
  for doc in serde_yaml_ng::Deserializer::from_str(raw_config) {
    let mut doc =
      serde_yaml_ng::Value::deserialize(doc).map_err(|_| {
        anyhow!(
          "In compose file {path:?}: failed to parse compose YAML"
        )
      })?;
    resolve_merges(path, &mut doc)?;
    check_compose_doc(path, &doc)?;
  }
  Ok(())
}

/// Resolves YAML merge keys (`<<`) repeatedly until none remain at
/// any nesting level, or fails closed if a `<<` key still remains.
fn resolve_merges(
  path: &str,
  doc: &mut serde_yaml_ng::Value,
) -> anyhow::Result<()> {
  const MAX_MERGE_PASSES: usize = 4;
  for _ in 0..MAX_MERGE_PASSES {
    if !has_merge_key(doc) {
      return Ok(());
    }
    doc.apply_merge().map_err(|_| {
      anyhow!(
        "In compose file {path:?}: failed to resolve YAML merge keys"
      )
    })?;
  }
  if has_merge_key(doc) {
    return Err(anyhow!(
      "In compose file {path:?}: failed to resolve YAML merge keys"
    ));
  }
  Ok(())
}

fn has_merge_key(val: &serde_yaml_ng::Value) -> bool {
  match val {
    serde_yaml_ng::Value::Mapping(map) => map.iter().any(|(k, v)| {
      matches!(k, serde_yaml_ng::Value::String(s) if s == "<<")
        || has_merge_key(v)
    }),
    serde_yaml_ng::Value::Sequence(seq) => {
      seq.iter().any(has_merge_key)
    }
    serde_yaml_ng::Value::Tagged(tagged) => {
      has_merge_key(&tagged.value)
    }
    _ => false,
  }
}

fn check_compose_doc(
  path: &str,
  doc: &serde_yaml_ng::Value,
) -> anyhow::Result<()> {
  if matches!(doc, serde_yaml_ng::Value::Null) {
    return Ok(());
  }
  let serde_yaml_ng::Value::Mapping(root) = doc else {
    return Err(anyhow!(
      "In compose file {path:?}: unsupported top-level YAML structure; expected a mapping"
    ));
  };

  for (k, v) in root {
    let serde_yaml_ng::Value::String(key) = k else {
      return Err(anyhow!(
        "In compose file {path:?}: non-string top-level key is not supported"
      ));
    };
    match key.to_ascii_lowercase().as_str() {
      "x-incus" => {
        let is_empty = matches!(v, serde_yaml_ng::Value::Null)
          || matches!(v, serde_yaml_ng::Value::Mapping(m) if m.is_empty());
        if !is_empty {
          return Err(anyhow!(
            "In compose file {path:?}, key '{key}': top-level 'x-incus' project config is not supported yet (see issue #13)"
          ));
        }
      }
      "x-incus-compose" => check_x_incus_compose(path, key, v)?,
      _ => {}
    }
  }
  Ok(())
}

fn check_x_incus_compose(
  path: &str,
  top_key: &str,
  val: &serde_yaml_ng::Value,
) -> anyhow::Result<()> {
  if matches!(val, serde_yaml_ng::Value::Null) {
    return Ok(());
  }
  let serde_yaml_ng::Value::Mapping(map) = val else {
    return Err(anyhow!(
      "In compose file {path:?}, key '{top_key}': expected a mapping"
    ));
  };
  for (k, v) in map {
    let serde_yaml_ng::Value::String(key) = k else {
      return Err(anyhow!(
        "In compose file {path:?}, key '{top_key}': non-string key is not supported"
      ));
    };
    match key.to_ascii_lowercase().as_str() {
      "network-driver" => {
        if !is_empty_driver_value(v) {
          return Err(anyhow!(
            "In compose file {path:?}, key '{top_key}.{key}': network driver settings are not supported yet (see issue #13)"
          ));
        }
      }
      "network" => {
        if matches!(v, serde_yaml_ng::Value::Null) {
          continue;
        }
        let serde_yaml_ng::Value::Mapping(net) = v else {
          return Err(anyhow!(
            "In compose file {path:?}, key '{top_key}.{key}': expected a mapping"
          ));
        };
        for (nk, nv) in net {
          let serde_yaml_ng::Value::String(nkey) = nk else {
            return Err(anyhow!(
              "In compose file {path:?}, key '{top_key}.{key}': non-string key is not supported"
            ));
          };
          if nkey.eq_ignore_ascii_case("driver")
            && !is_empty_driver_value(nv)
          {
            return Err(anyhow!(
              "In compose file {path:?}, key '{top_key}.{key}.{nkey}': network driver settings are not supported yet (see issue #13)"
            ));
          }
        }
      }
      _ => {}
    }
  }
  Ok(())
}

fn is_empty_driver_value(v: &serde_yaml_ng::Value) -> bool {
  matches!(v, serde_yaml_ng::Value::Null)
    || matches!(v, serde_yaml_ng::Value::String(s) if s.is_empty())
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
      record::forget(&client, project).await?;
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

  #[test]
  fn config_dir_uses_incus_compose_config_dir_and_local_pre_post() {
    use std::ffi::OsString;

    // INCUS_COMPOSE_CONFIG_DIR > XDG_CONFIG_HOME > HOME.
    assert_eq!(
      incus_compose_config_dir_from(
        Some(OsString::from("/custom/ic")),
        Some(OsString::from("/xdg")),
        Some(OsString::from("/home/u")),
      ),
      Some(PathBuf::from("/custom/ic"))
    );
    assert_eq!(
      incus_compose_config_dir_from(
        Some(OsString::from("")),
        Some(OsString::from("/xdg")),
        Some(OsString::from("/home/u")),
      ),
      Some(PathBuf::from("/xdg/incus-compose"))
    );
    assert_eq!(
      incus_compose_config_dir_from(
        None,
        Some(OsString::from("")),
        Some(OsString::from("/home/u")),
      ),
      Some(PathBuf::from("/home/u/.config/incus-compose"))
    );
    assert_eq!(
      incus_compose_config_dir_from(
        None,
        None,
        Some(OsString::from("")),
      ),
      None
    );
    assert_eq!(incus_compose_config_dir_from(None, None, None), None);
    // In this environment HOME is set, so incus_compose_config_dir() returns Some.
    if std::env::var_os("HOME").is_some_and(|h| !h.is_empty())
      || std::env::var_os("XDG_CONFIG_HOME")
        .is_some_and(|h| !h.is_empty())
      || std::env::var_os("INCUS_COMPOSE_CONFIG_DIR")
        .is_some_and(|h| !h.is_empty())
    {
      assert!(
        incus_compose_config_dir()
          .is_some_and(|p| !p.as_os_str().is_empty())
      );
    }

    let dir = crate::test_dir::test_dir("incus-pre-post");
    let compose = dir.join("compose.yaml");
    std::fs::write(&compose, "services: {}\n").unwrap();
    let files = ComposeFiles {
      directory: dir.display().to_string(),
      files: vec![compose.display().to_string()],
      env_files: Vec::new(),
    };

    let conf = dir.join("conf");
    std::fs::create_dir_all(&conf).unwrap();

    // Files incus-compose does NOT read (_pre.yaml, _post.yaml, local_pre.yml)
    // are ignored even if they contain x-incus.
    for ignored in ["_pre.yaml", "_post.yaml", "local_pre.yml"] {
      std::fs::write(
        conf.join(ignored),
        "x-incus:\n  user.a: ignored\n",
      )
      .unwrap();
    }
    check_compose_files_with(&files, Some(&conf)).unwrap();

    // local_pre.yaml without x-incus/driver is allowed.
    std::fs::write(conf.join("local_pre.yaml"), "services: {}\n")
      .unwrap();
    check_compose_files_with(&files, Some(&conf)).unwrap();

    // local_pre.yaml with x-incus is refused, naming file and key, never value.
    std::fs::write(
      conf.join("local_pre.yaml"),
      "x-incus:\n  user.secret: hunter2\n",
    )
    .unwrap();
    let e =
      check_compose_files_with(&files, Some(&conf)).unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("local_pre.yaml"), "{msg}");
    assert!(msg.contains("x-incus"), "{msg}");
    assert!(!msg.contains("hunter2"), "{msg}");
    std::fs::remove_file(conf.join("local_pre.yaml")).unwrap();

    // local_post.yaml with network driver is refused.
    std::fs::write(
      conf.join("local_post.yaml"),
      "x-incus-compose:\n  Network-Driver: bridge\n",
    )
    .unwrap();
    let e =
      check_compose_files_with(&files, Some(&conf)).unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("local_post.yaml"), "{msg}");
    assert!(msg.contains("x-incus-compose.Network-Driver"), "{msg}");
    assert!(!msg.contains("bridge"), "{msg}");
    std::fs::remove_file(conf.join("local_post.yaml")).unwrap();

    // Unreadable local_pre.yaml fails closed.
    std::fs::create_dir_all(conf.join("local_pre.yaml")).unwrap();
    let e =
      check_compose_files_with(&files, Some(&conf)).unwrap_err();
    assert!(e.to_string().contains("local_pre.yaml"), "{e}");
    std::fs::remove_dir(conf.join("local_pre.yaml")).unwrap();

    // N3(b): unreadable override file (compose.incus.yaml) fails closed.
    let override_path = dir.join("compose.incus.yaml");
    std::fs::create_dir_all(&override_path).unwrap();
    let e = check_compose_files_with(&files, None).unwrap_err();
    assert!(
      e.to_string().contains("Failed to read compose file"),
      "{e}"
    );
    assert!(e.to_string().contains("compose.incus.yaml"), "{e}");
    std::fs::remove_dir(&override_path).unwrap();

    // N3(b): unreadable compose file fails closed.
    std::fs::remove_file(&compose).unwrap();
    std::fs::create_dir_all(&compose).unwrap();
    let e = check_compose_files_with(&files, None).unwrap_err();
    assert!(
      e.to_string().contains("Failed to read compose file"),
      "{e}"
    );
    assert!(e.to_string().contains("compose.yaml"), "{e}");
  }

  #[test]
  fn check_compose_yaml_covers_all_refusals_and_allowed_cases() {
    // Allowed: empty doc, empty x-incus, empty x-incus-compose,
    // empty network-driver, aliases outside driver, non-ASCII, JSON,
    // MAC address, bare date, exclamation mark, UTF-8 BOM, multi-doc.
    for ok_yaml in [
      "",
      "---\n",
      "services: {}\n",
      "services: {}\nx-incus:\n",
      "services: {}\nx-incus: {}\n",
      "services: {}\nX-INCUS: {}\n",
      "services: {}\nx-incus-compose:\n",
      "services: {}\nx-incus-compose: {}\n",
      "services: {}\nx-incus-compose:\n  network-driver: \"\"\n",
      "services: {}\nx-incus-compose:\n  network-driver: null\n",
      "services: {}\nx-incus-compose:\n  network:\n",
      "services: {}\nx-incus-compose:\n  network: {}\n",
      "services: {}\nx-incus-compose:\n  network:\n    driver: \"\"\n",
      "services: {}\nx-incus-compose:\n  network:\n    driver: null\n",
      "x-ref: &r\n  a: 1\nservices: {}\nx-incus-compose:\n  network: {}\n  healthd:\n    x-incus: *r\n",
      "{name: café, services: {web: {image: nginx}}}\n",
      "{\"services\": {\"web\": {\"image\": \"nginx\"}}}\n",
      "services:\n  web:\n    image: nginx\n    mac_address: 00:16:3e:11:22:33\n    environment:\n      DATE: 2026-01-01 release\n      MSG: warning, !important\n",
      "\u{feff}services:\n  web:\n    image: nginx\n",
      "services:\n  web:\n    image: nginx\n---\nservices:\n  db:\n    image: postgres\n",
    ] {
      check_compose_yaml("compose.yaml", ok_yaml).unwrap_or_else(
        |e| panic!("expected ok for {ok_yaml:?}: {e}"),
      );
    }

    // Refused: every failure branch, naming file and key, never leaking value.
    for (yaml, expected_substr, forbidden_val) in [
      ("services: [", "failed to parse compose YAML", "services: ["),
      (
        "services: {}\n<<: 12345\n",
        "failed to resolve YAML merge keys",
        "12345",
      ),
      ("- secret_seq\n", "expected a mapping", "secret_seq"),
      ("!tag\nsecret_tag: 1\n", "expected a mapping", "secret_tag"),
      (
        "123: secret_num_key\n",
        "non-string top-level key",
        "secret_num_key",
      ),
      (
        "services: {}\nx-incus:\n  user.a: &v 0755\n",
        "key 'x-incus'",
        "0755",
      ),
      (
        "services: {}\nX-Incus:\n  user.a: secret_case\n",
        "key 'X-Incus'",
        "secret_case",
      ),
      (
        "services: {}\nx-incus: secret_scalar\n",
        "key 'x-incus'",
        "secret_scalar",
      ),
      (
        "services: {}\nx-incus: !reset {}\n",
        "key 'x-incus'",
        "!reset",
      ),
      (
        "{name: café, x-incus: {user.a: secret_cafe}, services: {}}\n",
        "key 'x-incus'",
        "secret_cafe",
      ),
      (
        "{\"services\": {}, \"x-incus\": {\"user.a\": \"secret_json\"}}\n",
        "key 'x-incus'",
        "secret_json",
      ),
      (
        "\u{feff}x-incus:\n  user.a: secret_bom\nservices: {}\n",
        "key 'x-incus'",
        "secret_bom",
      ),
      (
        "x-base: &b\n  x-incus:\n    user.a: secret_merged\n<<: *b\nservices: {}\n",
        "key 'x-incus'",
        "secret_merged",
      ),
      (
        "x-base: &b\n  x-incus-compose:\n    network:\n      driver: secret_merged_drv\n<<: *b\nservices: {}\n",
        "key 'x-incus-compose.network.driver'",
        "secret_merged_drv",
      ),
      (
        "x-drv: &d\n  Driver: secret_nested_merge\nservices: {}\nX-Incus-Compose:\n  Network:\n    <<: *d\n",
        "key 'X-Incus-Compose.Network.Driver'",
        "secret_nested_merge",
      ),
      // N1: two-level merge nesting through anchors, inline, merge lists,
      // and inside x-incus-compose / network.
      (
        "x-a: &a\n  x-incus:\n    user.a: secret_two_level\nx-b: &b\n  <<: *a\n<<: *b\nservices: {}\n",
        "key 'x-incus'",
        "secret_two_level",
      ),
      (
        "<<:\n  <<:\n    x-incus:\n      user.a: secret_inline_nested\nservices: {}\n",
        "key 'x-incus'",
        "secret_inline_nested",
      ),
      (
        "x-a: &a\n  x-incus:\n    user.a: secret_list_nested\nx-b: &b\n  <<: [*a]\n<<: [*b]\nservices: {}\n",
        "key 'x-incus'",
        "secret_list_nested",
      ),
      (
        "x-a: &a\n  network:\n    driver: ovn\nx-b: &b\n  <<: *a\nservices: {}\nx-incus-compose:\n  <<: *b\n",
        "key 'x-incus-compose.network.driver'",
        "ovn",
      ),
      (
        "x-a: &a\n  driver: ovn\nx-b: &b\n  <<: *a\nservices: {}\nx-incus-compose:\n  network:\n    <<: *b\n",
        "key 'x-incus-compose.network.driver'",
        "ovn",
      ),
      // Merge key inside a sequence with invalid target fails closed.
      (
        "services:\n  - <<: 12345\n",
        "failed to resolve YAML merge keys",
        "12345",
      ),
      // Merge key inside a tagged mapping with invalid target fails closed.
      (
        "services: !tag\n  <<: 12345\n",
        "failed to resolve YAML merge keys",
        "12345",
      ),
      (
        "services: {}\nx-incus-compose: secret_ic_scalar\n",
        "key 'x-incus-compose'",
        "secret_ic_scalar",
      ),
      (
        "services: {}\nx-incus-compose:\n  1: secret_ic_num_key\n",
        "key 'x-incus-compose'",
        "secret_ic_num_key",
      ),
      (
        "services: {}\nx-incus-compose:\n  network-driver: secret_flat\n",
        "key 'x-incus-compose.network-driver'",
        "secret_flat",
      ),
      (
        "services: {}\nx-incus-compose:\n  Network: secret_net_scalar\n",
        "key 'x-incus-compose.Network'",
        "secret_net_scalar",
      ),
      (
        "services: {}\nx-incus-compose:\n  network:\n    1: secret_net_num_key\n",
        "key 'x-incus-compose.network'",
        "secret_net_num_key",
      ),
      (
        "services: {}\nx-incus-compose:\n  network:\n    driver: !reset \"\"\n",
        "key 'x-incus-compose.network.driver'",
        "!reset",
      ),
      (
        "services: {}\n---\nx-incus:\n  user.a: secret_doc2\n",
        "key 'x-incus'",
        "secret_doc2",
      ),
    ] {
      let e = check_compose_yaml("compose.yaml", yaml)
        .expect_err(&format!("expected error for {yaml:?}"));
      let msg = e.to_string();
      assert!(msg.contains("compose.yaml"), "{msg}");
      assert!(msg.contains(expected_substr), "{msg}");
      assert!(
        !msg.contains(forbidden_val),
        "leaked {forbidden_val:?} in {msg}"
      );
    }

    // Merge nesting deeper than MAX_MERGE_PASSES resolves fails closed.
    let deep = format!(
      "{}x-incus: {{user.a: secret_deep}}{}\n",
      "<<: {".repeat(20),
      "}".repeat(20)
    );
    let e = check_compose_yaml("compose.yaml", &deep).unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("compose.yaml"), "{msg}");
    assert!(
      msg.contains("failed to resolve YAML merge keys"),
      "{msg}"
    );
    assert!(!msg.contains("secret_deep"), "{msg}");
  }

  #[test]
  fn build_run_args_builds_flags_and_refuses_detach_or_empty_service()
  {
    let minimal = build_run_args(&RunFlags {
      service: "web",
      command: None,
      no_tty: false,
      no_deps: false,
      detach: false,
      service_ports: false,
      workdir: None,
      user: None,
      entrypoint: None,
    })
    .unwrap();
    assert_eq!(minimal, ["run", "--rm", "--", "web"]);

    let cmd = strings(&["-c", "echo hi"]);
    let full = build_run_args(&RunFlags {
      service: "-weird",
      command: Some(&cmd),
      no_tty: true,
      no_deps: true,
      detach: false,
      service_ports: true,
      workdir: Some("/app"),
      user: Some("1000:1000"),
      entrypoint: Some("/bin/sh"),
    })
    .unwrap();
    assert_eq!(
      full,
      [
        "run",
        "--rm",
        "--no-tty",
        "--no-deps",
        "--service-ports",
        "--workdir",
        "/app",
        "--user",
        "1000:1000",
        "--entrypoint",
        "/bin/sh",
        "--",
        "-weird",
        "-c",
        "echo hi",
      ]
    );

    let detach_err = build_run_args(&RunFlags {
      service: "web",
      command: None,
      no_tty: false,
      no_deps: false,
      detach: true,
      service_ports: false,
      workdir: None,
      user: None,
      entrypoint: None,
    })
    .unwrap_err();
    let msg = detach_err.to_string();
    assert!(msg.contains("--rm"), "{msg}");
    assert!(msg.contains("-d"), "{msg}");
    assert!(msg.contains("--detach"), "{msg}");

    let empty_err = build_run_args(&RunFlags {
      service: "",
      command: None,
      no_tty: false,
      no_deps: false,
      detach: false,
      service_ports: false,
      workdir: None,
      user: None,
      entrypoint: None,
    })
    .unwrap_err();
    assert!(
      empty_err.to_string().contains("Service name"),
      "{empty_err}"
    );
  }

  #[test]
  fn run_env_override_yaml_escapes_dollars_and_validates_keys() {
    let env = HashMap::from([
      (
        String::from("Z_LAST"),
        String::from("pa$word $FOO ${BAR} $$"),
      ),
      (String::from("A_BOOL"), String::from("true")),
      (String::from("B_NUM"), String::from("123")),
      (String::from("C_EMPTY"), String::from("")),
      (String::from("D_MULTI"), String::from("line1\nline2")),
      (String::from("E.punct-_[0]"), String::from("a'b\"c: #x")),
    ]);
    let yaml = run_env_override_yaml("web", &env).unwrap();

    // Parse back and verify every value is a YAML string with `$` doubled.
    let parsed: serde_yaml_ng::Value =
      serde_yaml_ng::from_str(&yaml).unwrap();
    let env_map = parsed["services"]["web"]["environment"]
      .as_mapping()
      .unwrap();
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from("Z_LAST")))
        .and_then(|v| v.as_str()),
      Some("pa$$word $$FOO $${BAR} $$$$")
    );
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from("A_BOOL")))
        .and_then(|v| v.as_str()),
      Some("true")
    );
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from("B_NUM")))
        .and_then(|v| v.as_str()),
      Some("123")
    );
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from("C_EMPTY")))
        .and_then(|v| v.as_str()),
      Some("")
    );
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from("D_MULTI")))
        .and_then(|v| v.as_str()),
      Some("line1\nline2")
    );
    assert_eq!(
      env_map
        .get(serde_yaml_ng::Value::String(String::from(
          "E.punct-_[0]"
        )))
        .and_then(|v| v.as_str()),
      Some("a'b\"c: #x")
    );

    // Deterministic key order.
    let keys = env_map
      .keys()
      .map(|k| k.as_str().unwrap())
      .collect::<Vec<_>>();
    assert_eq!(
      keys,
      [
        "A_BOOL",
        "B_NUM",
        "C_EMPTY",
        "D_MULTI",
        "E.punct-_[0]",
        "Z_LAST"
      ]
    );

    // Service name with `$` is escaped too.
    let svc_yaml = run_env_override_yaml(
      "svc$1",
      &HashMap::from([(String::from("K"), String::from("V"))]),
    )
    .unwrap();
    let svc_parsed: serde_yaml_ng::Value =
      serde_yaml_ng::from_str(&svc_yaml).unwrap();
    assert!(svc_parsed["services"]["svc$$1"].is_mapping());

    // Empty service name is refused.
    run_env_override_yaml("", &env).unwrap_err();

    // Invalid env variable names are refused without leaking values.
    for bad_key in ["", "FOO=BAR", "A B", "$FOO", "A\nB"] {
      let e = run_env_override_yaml(
        "web",
        &HashMap::from([(
          bad_key.to_string(),
          String::from("top_secret_val"),
        )]),
      )
      .unwrap_err();
      let msg = e.to_string();
      assert!(msg.contains("Invalid run env variable name"), "{msg}");
      assert!(!msg.contains("top_secret_val"), "{msg}");
    }
  }

  #[tokio::test]
  async fn run_env_override_file_permissions_cleanup_and_errors() {
    use std::os::unix::fs::PermissionsExt;

    let base = crate::test_dir::test_dir("incus-run-env-file");

    // Normal write + explicit remove.
    let file = RunEnvOverrideFile::write_in(
      &base,
      String::from(
        "services:\n  web:\n    environment:\n      K: V\n",
      ),
    )
    .await
    .unwrap();
    let path = file.path();
    let dir = path.parent().unwrap().to_path_buf();
    assert!(path.exists());
    assert_eq!(
      std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
      0o700
    );
    assert_eq!(
      std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
      0o600
    );
    assert_eq!(file.path_string(), path.to_string_lossy());
    file.remove().await;
    assert!(!path.exists());
    assert!(!dir.exists());

    // Drop without remove (cancel / early return) still removes dir and file.
    let (drop_path, drop_dir) = {
      let file = RunEnvOverrideFile::write_in(
        &base,
        String::from("services: {}\n"),
      )
      .await
      .unwrap();
      let p = file.path();
      let d = p.parent().unwrap().to_path_buf();
      assert!(p.exists());
      (p, d)
    };
    assert!(!drop_path.exists());
    assert!(!drop_dir.exists());

    // Comma in base_dir is refused without creating anything.
    let comma_dir = base.join("a,b");
    let e = RunEnvOverrideFile::write_in(
      &comma_dir,
      String::from("services: {}\n"),
    )
    .await
    .err()
    .unwrap();
    assert!(e.to_string().contains("comma"), "{e}");
    assert!(!comma_dir.exists());

    // Unwritable base_dir (a regular file) fails closed.
    let not_a_dir = base.join("not-a-dir");
    std::fs::write(&not_a_dir, "x").unwrap();
    let e = RunEnvOverrideFile::write_in(
      &not_a_dir,
      String::from("services: {}\n"),
    )
    .await
    .err()
    .unwrap();
    assert!(
      e.to_string().contains("Failed to create run env directory"),
      "{e}"
    );
  }
}
