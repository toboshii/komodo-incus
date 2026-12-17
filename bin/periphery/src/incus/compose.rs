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

  let create_options =
    match load_project_create_options(&files, &up_extra_args) {
      Ok(options) => options,
      Err(e) => {
        res.logs.push(error_log("Parse Compose Services", e));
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
      load_project_create_options(&files, &[])?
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
/// Refuses any construct in those settings that Komodo cannot be sure
/// it reads the same way as incus-compose (interpolation `$`, merge
/// keys, tags, non-plain scalars, disagreeing network driver keys,
/// multi-document files containing those keys, or `_pre`/`_post`
/// config directory overrides containing those keys). Never prints
/// setting values in errors.
fn load_project_create_options(
  files: &ComposeFiles,
  up_extra_args: &[String],
) -> anyhow::Result<ProjectCreateOptions> {
  let env_network_driver =
    std::env::var("INCUS_COMPOSE_NETWORK_DRIVER")
      .ok()
      .filter(|v| !v.is_empty());
  let config_dir = incus_compose_config_dir();
  load_project_create_options_with(
    files,
    up_extra_args,
    env_network_driver.as_deref(),
    config_dir.as_deref(),
  )
}

fn incus_compose_config_dir() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("INCUS_COMPOSE_CONF")
    && !dir.is_empty()
  {
    return Some(PathBuf::from(dir));
  }
  if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
    && !dir.is_empty()
  {
    return Some(PathBuf::from(dir).join("incus-compose"));
  }
  std::env::var_os("HOME")
    .filter(|home| !home.is_empty())
    .map(|home| {
      PathBuf::from(home).join(".config").join("incus-compose")
    })
}

fn config_dir_override_files(config_dir: &Path) -> Vec<String> {
  [
    "local_pre.yaml",
    "local_pre.yml",
    "_pre.yaml",
    "_pre.yml",
    "local_post.yaml",
    "local_post.yml",
    "_post.yaml",
    "_post.yml",
  ]
  .into_iter()
  .map(|name| config_dir.join(name))
  .filter(|path| path.exists())
  .map(|path| path.to_string_lossy().into_owned())
  .collect()
}

fn has_network_driver_flag(args: &[String]) -> bool {
  args.iter().any(|arg| {
    arg == "--network-driver" || arg.starts_with("--network-driver=")
  })
}

fn load_project_create_options_with(
  files: &ComposeFiles,
  up_extra_args: &[String],
  env_network_driver: Option<&str>,
  config_dir: Option<&Path>,
) -> anyhow::Result<ProjectCreateOptions> {
  let overrides = incus_override_files(files);
  let mut merged_x_incus = HashMap::new();
  let mut merged_nested_driver: Option<String> = None;
  let mut merged_flat_driver: Option<String> = None;
  let mut refuse_if_features_networks: Option<String> = None;

  if has_network_driver_flag(up_extra_args) {
    refuse_if_features_networks = Some(String::from(
      "Passing --network-driver in extra_args is not supported yet when the Incus project would get features.networks=true. Set x-incus-compose.network.driver in the compose file instead.",
    ));
  } else if env_network_driver.is_some_and(|v| !v.is_empty()) {
    refuse_if_features_networks = Some(String::from(
      "Setting INCUS_COMPOSE_NETWORK_DRIVER is not supported yet when the Incus project would get features.networks=true. Set x-incus-compose.network.driver in the compose file instead.",
    ));
  }

  if let Some(dir) = config_dir {
    for path in config_dir_override_files(dir) {
      let contents =
        std::fs::read_to_string(&path).with_context(|| {
          format!("Failed to read incus-compose config file {path:?}")
        })?;
      let parsed = parse_compose_file(&path, &contents)?;
      if parsed.has_x_incus {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus': incus-compose config directory _pre/_post overrides are not supported yet for project config"
        ));
      }
      if parsed.has_network_driver_setting {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus-compose': incus-compose config directory _pre/_post overrides are not supported yet for network driver settings"
        ));
      }
      if refuse_if_features_networks.is_none() {
        refuse_if_features_networks =
          parsed.refuse_if_features_networks;
      }
    }
  }

  for path in files.files.iter().chain(&overrides) {
    let contents =
      std::fs::read_to_string(path).with_context(|| {
        format!("Failed to read compose file {path:?}")
      })?;
    let parsed = parse_compose_file(path, &contents)?;
    merged_x_incus.extend(parsed.x_incus);
    if let Some(d) = parsed.nested_network_driver {
      merged_nested_driver = Some(d);
    }
    if let Some(d) = parsed.flat_network_driver {
      merged_flat_driver = Some(d);
    }
    if refuse_if_features_networks.is_none() {
      refuse_if_features_networks =
        parsed.refuse_if_features_networks;
    }
  }

  let network_driver = match (
    merged_nested_driver,
    merged_flat_driver,
  ) {
    (Some(nested), Some(flat)) if nested != flat => {
      return Err(anyhow!(
        "In compose files: 'x-incus-compose.network.driver' and 'x-incus-compose.network-driver' disagree; set only one"
      ));
    }
    (Some(nested), _) => Some(nested),
    (None, Some(flat)) => Some(flat),
    (None, None) => None,
  };

  Ok(ProjectCreateOptions {
    x_incus: merged_x_incus,
    network_driver,
    refuse_if_features_networks,
  })
}

#[derive(Default)]
struct ParsedComposeFile {
  x_incus: HashMap<String, String>,
  nested_network_driver: Option<String>,
  flat_network_driver: Option<String>,
  has_x_incus: bool,
  has_network_driver_setting: bool,
  refuse_if_features_networks: Option<String>,
}

/// Parses a single compose YAML file (which may contain multiple YAML
/// documents), extracting `x-incus` project config, `x-incus-compose`
/// network driver, and any P2 refusal reason for OVN hosts.
fn parse_compose_file(
  path: &str,
  raw_config: &str,
) -> anyhow::Result<ParsedComposeFile> {
  use serde::Deserialize;

  let mut docs = Vec::new();
  for doc in serde_yaml_ng::Deserializer::from_str(raw_config) {
    docs.push(serde_yaml_ng::Value::deserialize(doc).with_context(
      || {
        format!(
          "In compose file {path:?}: failed to parse compose YAML"
        )
      },
    )?);
  }

  let mut result = ParsedComposeFile::default();

  if docs.len() > 1 {
    for doc in &docs {
      if matches!(doc, serde_yaml_ng::Value::Tagged(_)) {
        return Err(anyhow!(
          "In compose file {path:?}: YAML tags in multi-document compose files are not supported yet"
        ));
      }
      if let serde_yaml_ng::Value::Mapping(root) = doc {
        if mapping_get(root, "x-incus").is_some() {
          return Err(anyhow!(
            "In compose file {path:?}, key 'x-incus': multiple YAML documents in one file are not supported yet when 'x-incus' is set"
          ));
        }
        if let Some(ic) = mapping_get(root, "x-incus-compose")
          && has_network_driver_in_value(ic)
        {
          return Err(anyhow!(
            "In compose file {path:?}, key 'x-incus-compose': multiple YAML documents in one file are not supported yet when network driver settings are set"
          ));
        }
        if result.refuse_if_features_networks.is_none() {
          result.refuse_if_features_networks =
            check_features_networks_compat(path, root);
        }
      }
    }
    return Ok(result);
  }

  let Some(doc) = docs.into_iter().next() else {
    return Ok(result);
  };
  if matches!(doc, serde_yaml_ng::Value::Null) {
    return Ok(result);
  }
  if matches!(doc, serde_yaml_ng::Value::Tagged(_)) {
    return Err(anyhow!(
      "In compose file {path:?}: YAML tags at the document root are not supported yet"
    ));
  }
  let serde_yaml_ng::Value::Mapping(root) = doc else {
    return Ok(result);
  };

  if let Some(x_incus_val) = mapping_get(&root, "x-incus") {
    result.has_x_incus = true;
    result.x_incus = parse_x_incus_mapping(path, x_incus_val)?;
    validate_raw_section(raw_config, path, "x-incus")?;
  }

  if let Some(ic_val) = mapping_get(&root, "x-incus-compose") {
    let (nested, flat, has_driver) =
      parse_x_incus_compose(path, raw_config, ic_val)?;
    result.nested_network_driver = nested;
    result.flat_network_driver = flat;
    result.has_network_driver_setting = has_driver;
  }

  result.refuse_if_features_networks =
    check_features_networks_compat(path, &root);

  Ok(result)
}

fn mapping_get<'a>(
  map: &'a serde_yaml_ng::Mapping,
  key: &str,
) -> Option<&'a serde_yaml_ng::Value> {
  map.get(serde_yaml_ng::Value::String(key.to_string()))
}

fn has_merge_key(map: &serde_yaml_ng::Mapping) -> bool {
  mapping_get(map, "<<").is_some()
}

fn has_network_driver_in_value(val: &serde_yaml_ng::Value) -> bool {
  match val {
    serde_yaml_ng::Value::Tagged(_) => true,
    serde_yaml_ng::Value::Mapping(map) => {
      has_merge_key(map)
        || mapping_get(map, "network").is_some()
        || mapping_get(map, "network-driver").is_some()
    }
    serde_yaml_ng::Value::Null => false,
    _ => true,
  }
}

fn parse_x_incus_mapping(
  path: &str,
  val: &serde_yaml_ng::Value,
) -> anyhow::Result<HashMap<String, String>> {
  if matches!(val, serde_yaml_ng::Value::Tagged(_)) {
    return Err(anyhow!(
      "In compose file {path:?}, key 'x-incus': YAML tags are not supported yet"
    ));
  }
  let serde_yaml_ng::Value::Mapping(map) = val else {
    return Err(anyhow!(
      "In compose file {path:?}, key 'x-incus': expected a mapping of project config keys"
    ));
  };
  let mut out = HashMap::with_capacity(map.len());
  for (k, v) in map {
    let serde_yaml_ng::Value::String(key) = k else {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus': non-string keys are not supported yet"
      ));
    };
    if key == "<<" {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus.<<': YAML merge keys are not supported yet"
      ));
    }
    if key.contains('$') {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus': variable interpolation ('$') in keys is not supported yet"
      ));
    }
    let string_value = match v {
      serde_yaml_ng::Value::Tagged(_) => {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus.{key}': YAML tags are not supported yet"
        ));
      }
      serde_yaml_ng::Value::String(s) => {
        if s.contains('$') {
          return Err(anyhow!(
            "In compose file {path:?}, key 'x-incus.{key}': variable interpolation ('$') is not supported yet"
          ));
        }
        s.clone()
      }
      serde_yaml_ng::Value::Bool(b) => b.to_string(),
      serde_yaml_ng::Value::Number(n) if n.is_i64() || n.is_u64() => {
        n.to_string()
      }
      serde_yaml_ng::Value::Number(_) => {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus.{key}': only plain strings, booleans and decimal integers are supported yet"
        ));
      }
      serde_yaml_ng::Value::Null => {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus.{key}': null values are not supported yet; only plain strings, booleans and decimal integers are supported"
        ));
      }
      serde_yaml_ng::Value::Sequence(_)
      | serde_yaml_ng::Value::Mapping(_) => {
        return Err(anyhow!(
          "In compose file {path:?}, key 'x-incus.{key}': non-scalar values are not supported yet"
        ));
      }
    };
    out.insert(key.clone(), string_value);
  }
  Ok(out)
}

fn parse_x_incus_compose(
  path: &str,
  raw_config: &str,
  val: &serde_yaml_ng::Value,
) -> anyhow::Result<(Option<String>, Option<String>, bool)> {
  if matches!(val, serde_yaml_ng::Value::Tagged(_)) {
    return Err(anyhow!(
      "In compose file {path:?}, key 'x-incus-compose': YAML tags are not supported yet"
    ));
  }
  if matches!(val, serde_yaml_ng::Value::Null) {
    return Ok((None, None, false));
  }
  let serde_yaml_ng::Value::Mapping(ic) = val else {
    return Err(anyhow!(
      "In compose file {path:?}, key 'x-incus-compose': expected a mapping"
    ));
  };
  if has_merge_key(ic) {
    return Err(anyhow!(
      "In compose file {path:?}, key 'x-incus-compose.<<': YAML merge keys are not supported yet"
    ));
  }

  let has_network = mapping_get(ic, "network").is_some();
  let has_flat = mapping_get(ic, "network-driver").is_some();
  if !has_network && !has_flat {
    return Ok((None, None, false));
  }

  let mut nested_driver = None;
  if let Some(net_val) = mapping_get(ic, "network") {
    if matches!(net_val, serde_yaml_ng::Value::Tagged(_)) {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus-compose.network': YAML tags are not supported yet"
      ));
    }
    let serde_yaml_ng::Value::Mapping(net) = net_val else {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus-compose.network': expected a mapping"
      ));
    };
    if has_merge_key(net) {
      return Err(anyhow!(
        "In compose file {path:?}, key 'x-incus-compose.network.<<': YAML merge keys are not supported yet"
      ));
    }
    if let Some(drv_val) = mapping_get(net, "driver") {
      nested_driver = Some(parse_driver_value(
        path,
        "x-incus-compose.network.driver",
        drv_val,
      )?);
    }
  }

  let mut flat_driver = None;
  if let Some(drv_val) = mapping_get(ic, "network-driver") {
    flat_driver = Some(parse_driver_value(
      path,
      "x-incus-compose.network-driver",
      drv_val,
    )?);
  }

  if let (Some(nested), Some(flat)) = (&nested_driver, &flat_driver)
    && nested != flat
  {
    return Err(anyhow!(
      "In compose file {path:?}: 'x-incus-compose.network.driver' and 'x-incus-compose.network-driver' disagree; set only one"
    ));
  }

  validate_raw_section(raw_config, path, "x-incus-compose")?;

  let has_driver = nested_driver.is_some() || flat_driver.is_some();
  Ok((nested_driver, flat_driver, has_driver))
}

fn parse_driver_value(
  path: &str,
  key: &str,
  val: &serde_yaml_ng::Value,
) -> anyhow::Result<String> {
  match val {
    serde_yaml_ng::Value::Tagged(_) => Err(anyhow!(
      "In compose file {path:?}, key '{key}': YAML tags are not supported yet"
    )),
    serde_yaml_ng::Value::String(s) => {
      if s.contains('$') {
        return Err(anyhow!(
          "In compose file {path:?}, key '{key}': variable interpolation ('$') is not supported yet"
        ));
      }
      if !matches!(s.as_str(), "auto" | "bridge" | "ovn") {
        return Err(anyhow!(
          "In compose file {path:?}, key '{key}': invalid network driver (expected auto, bridge or ovn)"
        ));
      }
      Ok(s.clone())
    }
    _ => Err(anyhow!(
      "In compose file {path:?}, key '{key}': expected a plain string (auto, bridge or ovn)"
    )),
  }
}

/// Checks for compose constructs that can force bridge networking or
/// hide NAT published ports when the Incus project would get
/// `features.networks=true` (P2). Returns `Some(reason)` to refuse on
/// such a host, or `None` if safe.
fn check_features_networks_compat(
  path: &str,
  root: &serde_yaml_ng::Mapping,
) -> Option<String> {
  if let Some(include) = mapping_get(root, "include") {
    let empty = matches!(include, serde_yaml_ng::Value::Null)
      || matches!(include, serde_yaml_ng::Value::Sequence(s) if s.is_empty());
    if !empty {
      return Some(format!(
        "In compose file {path:?}, key 'include': top-level 'include' is not supported yet when the Incus project would get features.networks=true"
      ));
    }
  }
  let Some(services_val) = mapping_get(root, "services") else {
    return None;
  };
  if matches!(services_val, serde_yaml_ng::Value::Null) {
    return None;
  }
  let serde_yaml_ng::Value::Mapping(services) = services_val else {
    return Some(format!(
      "In compose file {path:?}, key 'services': cannot inspect ports for NAT compatibility when the Incus project would get features.networks=true"
    ));
  };
  if has_merge_key(services) {
    return Some(format!(
      "In compose file {path:?}, key 'services.<<': YAML merge keys are not supported yet when the Incus project would get features.networks=true"
    ));
  }
  for (svc_key, svc_val) in services {
    let svc_name = svc_key.as_str().unwrap_or("<service>");
    if matches!(svc_val, serde_yaml_ng::Value::Null) {
      continue;
    }
    let serde_yaml_ng::Value::Mapping(svc) = svc_val else {
      return Some(format!(
        "In compose file {path:?}, key 'services.{svc_name}': cannot inspect service for NAT ports when the Incus project would get features.networks=true"
      ));
    };
    if has_merge_key(svc) {
      return Some(format!(
        "In compose file {path:?}, key 'services.{svc_name}.<<': YAML merge keys are not supported yet when the Incus project would get features.networks=true"
      ));
    }
    if let Some(extends) = mapping_get(svc, "extends")
      && !matches!(extends, serde_yaml_ng::Value::Null)
    {
      return Some(format!(
        "In compose file {path:?}, key 'services.{svc_name}.extends': 'extends' is not supported yet when the Incus project would get features.networks=true"
      ));
    }
    let Some(ports_val) = mapping_get(svc, "ports") else {
      continue;
    };
    if matches!(ports_val, serde_yaml_ng::Value::Null) {
      continue;
    }
    let serde_yaml_ng::Value::Sequence(ports) = ports_val else {
      return Some(format!(
        "In compose file {path:?}, key 'services.{svc_name}.ports': cannot inspect ports for NAT compatibility when the Incus project would get features.networks=true"
      ));
    };
    for port in ports {
      match port {
        // Short syntax cannot set x-incus-compose.nat.
        serde_yaml_ng::Value::String(_) => {}
        serde_yaml_ng::Value::Number(n)
          if n.is_i64() || n.is_u64() => {}
        serde_yaml_ng::Value::Mapping(port_map) => {
          if has_merge_key(port_map) {
            return Some(format!(
              "In compose file {path:?}, key 'services.{svc_name}.ports': YAML merge keys in ports are not supported yet when the Incus project would get features.networks=true"
            ));
          }
          let Some(ic_val) = mapping_get(port_map, "x-incus-compose")
          else {
            continue;
          };
          if matches!(ic_val, serde_yaml_ng::Value::Null) {
            continue;
          }
          let serde_yaml_ng::Value::Mapping(ic_map) = ic_val else {
            return Some(format!(
              "In compose file {path:?}, key 'services.{svc_name}.ports[].x-incus-compose': cannot inspect port NAT setting when the Incus project would get features.networks=true"
            ));
          };
          if has_merge_key(ic_map) {
            return Some(format!(
              "In compose file {path:?}, key 'services.{svc_name}.ports[].x-incus-compose': YAML merge keys are not supported yet when the Incus project would get features.networks=true"
            ));
          }
          if let Some(nat_val) = mapping_get(ic_map, "nat") {
            match nat_val {
              serde_yaml_ng::Value::Bool(false) => {}
              serde_yaml_ng::Value::Bool(true) => {
                return Some(format!(
                  "In compose file {path:?}, key 'services.{svc_name}.ports[].x-incus-compose.nat': published port NAT is not supported when the Incus project would get features.networks=true. Set x-incus-compose.network.driver to 'bridge' in the compose file."
                ));
              }
              _ => {
                return Some(format!(
                  "In compose file {path:?}, key 'services.{svc_name}.ports[].x-incus-compose.nat': cannot determine port NAT setting when the Incus project would get features.networks=true"
                ));
              }
            }
          }
        }
        _ => {
          return Some(format!(
            "In compose file {path:?}, key 'services.{svc_name}.ports': cannot inspect port entry when the Incus project would get features.networks=true"
          ));
        }
      }
    }
  }
  None
}

/// Validates the raw YAML text of a top-level `x-incus` or
/// `x-incus-compose` section for constructs that `serde_yaml_ng::Value`
/// normalizes differently from Go's `yaml.v3` (standard `!!` tags,
/// aliases `*`, leading-zero/non-decimal integers like `0755`/`0x10`,
/// underscored numbers like `1_000`, and bare ISO dates like
/// `2026-01-01`). Never prints the raw value in errors.
fn validate_raw_section(
  raw_config: &str,
  path: &str,
  top_key: &str,
) -> anyhow::Result<()> {
  let Some(section) = extract_raw_top_section(raw_config, top_key)
  else {
    return Err(anyhow!(
      "In compose file {path:?}, key '{top_key}': unsupported YAML layout for '{top_key}'"
    ));
  };
  scan_raw_yaml_values(&section, path, top_key)
}

fn extract_raw_top_section(
  raw_config: &str,
  top_key: &str,
) -> Option<String> {
  // First check standard block-style top-level key at column 0.
  let mut lines = raw_config.lines().peekable();
  let mut collected = String::new();
  let mut found = false;
  while let Some(line) = lines.next() {
    if let Some(after) = strip_top_level_key(line, top_key) {
      found = true;
      collected.push_str(after);
      collected.push('\n');
      while let Some(&next) = lines.peek() {
        let trimmed = next.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
          collected.push_str(lines.next().unwrap());
          collected.push('\n');
        } else if next.starts_with([' ', '\t']) {
          collected.push_str(lines.next().unwrap());
          collected.push('\n');
        } else {
          break;
        }
      }
    }
  }
  if found {
    return Some(collected);
  }
  // Fallback: top-level flow mapping `{ ..., x-incus: { ... } }`.
  extract_flow_key_value(raw_config, top_key)
}

fn strip_top_level_key<'a>(
  line: &'a str,
  key: &str,
) -> Option<&'a str> {
  for candidate in
    [key.to_string(), format!("\"{key}\""), format!("'{key}'")]
  {
    if let Some(rest) = line.strip_prefix(&candidate)
      && let Some(after_colon) =
        rest.trim_start_matches(' ').strip_prefix(':')
      && (after_colon.is_empty()
        || after_colon.starts_with([' ', '\t', '#']))
    {
      return Some(after_colon);
    }
  }
  None
}

fn extract_flow_key_value(
  raw_config: &str,
  key: &str,
) -> Option<String> {
  let bytes = raw_config.as_bytes();
  let mut i = 0;
  let mut in_single = false;
  let mut in_double = false;
  while i < bytes.len() {
    let b = bytes[i];
    if in_single {
      if b == b'\'' {
        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
          i += 2;
          continue;
        }
        in_single = false;
      }
      i += 1;
      continue;
    }
    if in_double {
      if b == b'\\' {
        i += 2;
        continue;
      }
      if b == b'"' {
        in_double = false;
      }
      i += 1;
      continue;
    }
    if b == b'#' {
      while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
      }
      continue;
    }
    if b == b'\'' {
      in_single = true;
      i += 1;
      continue;
    }
    if b == b'"' {
      in_double = true;
      i += 1;
      continue;
    }
    if raw_config[i..].starts_with(key) {
      let prev_ok = i == 0
        || matches!(
          bytes[i - 1],
          b'{' | b',' | b' ' | b'\t' | b'\n' | b'\r'
        );
      let after_key = &raw_config[i + key.len()..];
      if prev_ok
        && let Some(after_colon) =
          after_key.trim_start_matches(' ').strip_prefix(':')
      {
        // Take balanced braces/brackets until top-level `,` or `}`.
        let mut depth = 0i32;
        let mut s_single = false;
        let mut s_double = false;
        let mut end = after_colon.len();
        let ab = after_colon.as_bytes();
        let mut j = 0;
        while j < ab.len() {
          let c = ab[j];
          if s_single {
            if c == b'\'' {
              if j + 1 < ab.len() && ab[j + 1] == b'\'' {
                j += 2;
                continue;
              }
              s_single = false;
            }
            j += 1;
            continue;
          }
          if s_double {
            if c == b'\\' {
              j += 2;
              continue;
            }
            if c == b'"' {
              s_double = false;
            }
            j += 1;
            continue;
          }
          match c {
            b'\'' => s_single = true,
            b'"' => s_double = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
              if depth == 0 {
                end = j;
                break;
              }
              depth -= 1;
            }
            b',' if depth == 0 => {
              end = j;
              break;
            }
            _ => {}
          }
          j += 1;
        }
        return Some(after_colon[..end].to_string());
      }
    }
    i += 1;
  }
  None
}

fn scan_raw_yaml_values(
  section: &str,
  path: &str,
  top_key: &str,
) -> anyhow::Result<()> {
  let bytes = section.as_bytes();
  let mut i = 0;
  let mut expect_value = true;
  let mut flow_depth = 0usize;
  let mut line_start = true;
  let mut block_scalar_indent: Option<usize> = None;

  while i < bytes.len() {
    if let Some(min_indent) = block_scalar_indent {
      // Consume indented block scalar body lines (always plain strings).
      let start = i;
      let mut indent = 0;
      while i < bytes.len() && bytes[i] == b' ' {
        indent += 1;
        i += 1;
      }
      if i < bytes.len() && bytes[i] == b'\n' {
        i += 1;
        continue;
      }
      if indent >= min_indent {
        while i < bytes.len() && bytes[i] != b'\n' {
          i += 1;
        }
        if i < bytes.len() {
          i += 1;
        }
        continue;
      }
      // Block scalar ended; rewind to start of this line.
      block_scalar_indent = None;
      i = start;
      line_start = true;
      expect_value = false;
    }

    let b = bytes[i];
    if b == b'\n' || b == b'\r' {
      i += 1;
      line_start = true;
      if flow_depth == 0 {
        expect_value = false;
      }
      continue;
    }
    if b == b' ' || b == b'\t' {
      i += 1;
      continue;
    }
    if b == b'#' {
      while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
      }
      continue;
    }
    line_start = false;

    match b {
      b'\'' => {
        i += 1;
        while i < bytes.len() {
          if bytes[i] == b'\'' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
              i += 2;
              continue;
            }
            i += 1;
            break;
          }
          i += 1;
        }
      }
      b'"' => {
        i += 1;
        while i < bytes.len() {
          if bytes[i] == b'\\' {
            i += 2;
            continue;
          }
          if bytes[i] == b'"' {
            i += 1;
            break;
          }
          i += 1;
        }
      }
      b'{' | b'[' => {
        flow_depth += 1;
        expect_value = false;
        i += 1;
      }
      b'}' | b']' => {
        flow_depth = flow_depth.saturating_sub(1);
        expect_value = false;
        i += 1;
      }
      b',' => {
        expect_value = false;
        i += 1;
      }
      b':' => {
        expect_value = true;
        i += 1;
      }
      b'|' | b'>' if expect_value && flow_depth == 0 => {
        // Block scalar header: skip to end of line, then skip indented body.
        let line_indent = current_line_indent(section, i);
        while i < bytes.len() && bytes[i] != b'\n' {
          i += 1;
        }
        if i < bytes.len() {
          i += 1;
        }
        block_scalar_indent = Some(line_indent + 1);
      }
      _ => {
        // Read an unquoted scalar token.
        let start = i;
        while i < bytes.len() {
          let c = bytes[i];
          if matches!(
            c,
            b'\n' | b'\r' | b'#' | b',' | b'{' | b'}' | b'[' | b']'
          ) {
            break;
          }
          if c == b':'
            && (i + 1 >= bytes.len()
              || matches!(
                bytes[i + 1],
                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']'
              ))
          {
            break;
          }
          i += 1;
        }
        let token = section[start..i].trim();
        if token.is_empty() {
          continue;
        }
        if token.starts_with('!') {
          return Err(anyhow!(
            "In compose file {path:?}, key '{top_key}': YAML tags are not supported yet"
          ));
        }
        if token.starts_with('*') {
          return Err(anyhow!(
            "In compose file {path:?}, key '{top_key}': YAML aliases are not supported yet"
          ));
        }
        if expect_value
          && let Some(kind) = is_ambiguous_unquoted_scalar(token)
        {
          return Err(anyhow!(
            "In compose file {path:?}, key '{top_key}': {kind} values are not supported yet; use a quoted string, boolean or plain decimal integer"
          ));
        }
      }
    }
  }
  let _ = line_start;
  Ok(())
}

fn current_line_indent(s: &str, pos: usize) -> usize {
  let line_begin = s[..pos].rfind('\n').map_or(0, |idx| idx + 1);
  s[line_begin..pos]
    .bytes()
    .take_while(|&b| b == b' ')
    .count()
}

fn is_ambiguous_unquoted_scalar(token: &str) -> Option<&'static str> {
  // Check if any whitespace-separated leading tag/alias snuck in.
  let first = token.split_whitespace().next()?;
  if first.starts_with('!') {
    return Some("YAML tag");
  }
  if first.starts_with('*') {
    return Some("YAML alias");
  }
  let rest = token
    .strip_prefix('+')
    .or_else(|| token.strip_prefix('-'))
    .unwrap_or(token);
  if rest.starts_with('0') && rest.len() > 1 {
    let second = rest.as_bytes()[1];
    if second.is_ascii_digit() {
      return Some("leading-zero integer");
    }
    if matches!(second, b'o' | b'O' | b'x' | b'X' | b'b' | b'B') {
      return Some("non-decimal integer");
    }
  }
  if rest.contains('_')
    && rest.starts_with(|c: char| c.is_ascii_digit())
    && rest
      .chars()
      .all(|c| c.is_ascii_digit() || matches!(c, '_' | '.'))
  {
    return Some("underscored number");
  }
  if looks_like_bare_date(token) {
    return Some("bare date/timestamp");
  }
  None
}

fn looks_like_bare_date(s: &str) -> bool {
  let bytes = s.as_bytes();
  if bytes.len() < 8 {
    return false;
  }
  if !bytes[0..4].iter().all(u8::is_ascii_digit) || bytes[4] != b'-' {
    return false;
  }
  let mut idx = 5;
  let month_start = idx;
  while idx < bytes.len() && bytes[idx].is_ascii_digit() {
    idx += 1;
  }
  let month_len = idx - month_start;
  if !(1..=2).contains(&month_len)
    || idx >= bytes.len()
    || bytes[idx] != b'-'
  {
    return false;
  }
  idx += 1;
  let day_start = idx;
  while idx < bytes.len() && bytes[idx].is_ascii_digit() {
    idx += 1;
  }
  let day_len = idx - day_start;
  if !(1..=2).contains(&day_len) {
    return false;
  }
  idx == bytes.len() || matches!(bytes[idx], b'T' | b't' | b' ')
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
  fn env_network_driver_and_config_dir_overrides_are_checked() {
    let dir = crate::test_dir::test_dir("incus-pre-post");
    let compose = dir.join("compose.yaml");
    std::fs::write(&compose, "services: {}\n").unwrap();
    let files = ComposeFiles {
      directory: dir.display().to_string(),
      files: vec![compose.display().to_string()],
      env_files: Vec::new(),
    };

    // INCUS_COMPOSE_NETWORK_DRIVER sets refuse_if_features_networks.
    let opts = load_project_create_options_with(
      &files,
      &[],
      Some("bridge"),
      None,
    )
    .unwrap();
    assert!(
      opts
        .refuse_if_features_networks
        .as_deref()
        .is_some_and(|r| r.contains("INCUS_COMPOSE_NETWORK_DRIVER"))
    );

    // Config dir with local_pre.yaml without x-incus/driver is allowed.
    let conf = dir.join("conf");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(conf.join("local_pre.yaml"), "services: {}\n")
      .unwrap();
    load_project_create_options_with(&files, &[], None, Some(&conf))
      .unwrap();

    // local_pre.yaml with x-incus is refused, naming file and key.
    std::fs::write(
      conf.join("local_pre.yaml"),
      "x-incus:\n  user.secret: hunter2\n",
    )
    .unwrap();
    let e = load_project_create_options_with(
      &files,
      &[],
      None,
      Some(&conf),
    )
    .unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("local_pre.yaml"), "{msg}");
    assert!(msg.contains("x-incus"), "{msg}");
    assert!(!msg.contains("hunter2"), "{msg}");
    std::fs::remove_file(conf.join("local_pre.yaml")).unwrap();

    // _post.yaml with network driver is refused.
    std::fs::write(
      conf.join("_post.yaml"),
      "x-incus-compose:\n  network-driver: bridge\n",
    )
    .unwrap();
    let e = load_project_create_options_with(
      &files,
      &[],
      None,
      Some(&conf),
    )
    .unwrap_err();
    let msg = e.to_string();
    assert!(msg.contains("_post.yaml"), "{msg}");
    assert!(msg.contains("x-incus-compose"), "{msg}");
  }
}
