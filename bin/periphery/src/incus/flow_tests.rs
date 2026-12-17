//! Whole requests against the fake Incus host ([super::fake]): what
//! runs, what is refused, and what a failure leaves.

use komodo_client::entities::{SystemCommand, update::Log};
use mogh_resolver::Resolve;
use periphery_client::api::{
  DeployStackResponse, compose::*, docker::PruneImages,
  poll::PollStatus,
};
use serde_json::json;
use uuid::Uuid;

use super::{
  compose::{execute, pull, up},
  fake::FakeIncus,
  lists::incus_lists,
};
use crate::api::{
  Args, PeripheryRequest,
  poll::{information, runtime_lists},
};

fn args() -> Args {
  Args {
    core: String::from("core"),
    id: Uuid::new_v4(),
  }
}

async fn deploy(
  fake: &FakeIncus,
  stack: komodo_client::entities::stack::Stack,
  services: &[&str],
) -> DeployStackResponse {
  up(fake.up(stack, services), &args()).await.unwrap()
}

async fn run(project: &str, command: &str) -> Log {
  execute(ComposeExecution {
    project: project.to_string(),
    command: command.to_string(),
  })
  .await
}

#[track_caller]
fn ok(res: &DeployStackResponse) {
  assert!(res.deployed, "{:#?}", res.logs);
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
}

/// The last log failed at this stage, with this in its output.
#[track_caller]
fn failed(logs: &[Log], stage: &str, text: &str) {
  let log = logs.last().unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, stage, "{logs:#?}");
  assert!(log.stderr.contains(text), "{log:#?}");
}

#[tokio::test]
async fn a_deploy_makes_the_project_komodos() {
  let fake = FakeIncus::start("deploy");
  fake.set(
    "config",
    "services: {web: {image: 'nginx:hush'}, db: {image: pg}}",
  );
  let mut request = fake.up(fake.stack("my_app"), &[]);
  request
    .replacers
    .push((String::from("hush"), String::from("SECRET")));
  let res = up(request, &args()).await.unwrap();
  ok(&res);
  assert_eq!(fake.calls(), ["my_app: config", "my_app: up -d"]);
  let files = std::fs::read_to_string(fake.path("files")).unwrap();
  assert!(files.contains("/app/compose.yaml"), "{files}");
  assert_eq!(
    fake.instances("my-app"),
    ["db-1 Running", "web-1 Running"]
  );

  let record = fake.record("my-app").unwrap();
  assert_eq!(record.project, "my_app");
  assert_eq!(record.incus_compose_version.unwrap(), "1.5.0");
  // The project is created with incus-compose's description,
  // features.profiles and Komodo's deploy record mark.
  assert_eq!(
    fake.project_json("my-app")["description"],
    json!("incus-compose: my_app")
  );
  assert_eq!(
    fake.project_config("my-app"),
    json!({
      "features.profiles": "true",
      "user.komodo.record": record.id,
    })
  );

  let images = res
    .services
    .iter()
    .map(|s| s.image.as_str())
    .collect::<Vec<_>>();
  assert_eq!(images.len(), 2);
  // Core needs the real image, the shown config has no secret.
  assert!(images.contains(&"nginx:hush"));
  let shown = res.merged_config.unwrap();
  assert!(shown.contains("nginx:<SECRET>"), "{shown}");
  assert!(
    res.logs.iter().all(|log| !log.stdout.contains("hush")),
    "{:#?}",
    res.logs
  );

  // Again: the same record.
  ok(&deploy(&fake, fake.stack("my_app"), &["web"]).await);
  assert_eq!(
    fake.calls(),
    ["my_app: config", "my_app: up -d -- web"]
  );
  assert_eq!(fake.record("my-app").unwrap().id, record.id);
}

#[tokio::test]
async fn a_project_made_by_hand_is_never_changed() {
  let fake = FakeIncus::start("foreign");
  fake.project("app", None);
  fake.service("app", "web");
  let before = fake.project_config("app");
  let refused = "not created by Komodo";

  let mut stack = fake.stack("app");
  stack.config.destroy_before_deploy = true;
  stack.config.pre_deploy = SystemCommand {
    path: String::new(),
    command: format!("touch {}", fake.path("hook-ran").display()),
    shell_mode: false,
  };
  let res = deploy(&fake, stack.clone(), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Check Incus Project", refused);
  let res = pull(fake.pull(stack), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", refused);
  for command in
    ["start", "stop", "restart", "pause", "unpause", "down"]
  {
    failed(&[run("app", command).await], "Compose Command", refused);
  }

  assert!(fake.calls().is_empty());
  assert!(!fake.path("hook-ran").exists());
  assert_eq!(fake.project_config("app"), before);
  assert_eq!(fake.instances("app"), ["web-1 Running"]);
  assert!(fake.record("app").is_none());
  assert!(incus_lists().await.unwrap().containers.is_empty());

  // Neither is one under the name the Stack had before.
  let mut stack = fake.stack("other");
  stack.info.deployed_project_name = Some(String::from("app"));
  let res = deploy(&fake, stack, &[]).await;
  failed(&res.logs, "Check Incus Project", refused);
  assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn unsupported_settings_stop_a_deploy_and_a_pull() {
  let fake = FakeIncus::start("unsupported");
  let mut stack = fake.stack("app");
  stack.config.registry_provider = String::from("ghcr.io");
  stack.config.registry_account = String::from("me");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, "Check Stack", "registry account");
  let mut request = fake.pull(stack);
  let res = pull(request.clone(), &args()).await.unwrap();
  failed(&res.logs, "Check Stack", "registry account");
  // Only the files are written: nothing needs the registry.
  request.write_only = true;
  let res = pull(request, &args()).await.unwrap();
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
  assert!(fake.calls().is_empty());
  assert!(fake.record("app").is_none());
}

#[tokio::test]
async fn a_deploy_stops_at_the_step_which_fails() {
  let fake = FakeIncus::start("fails");
  let mut stack = fake.stack("app");
  stack.config.run_build = true;
  stack.config.auto_pull = true;
  stack.config.force_recreate = true;
  stack.config.build_extra_args = vec![String::from("--no-cache")];
  stack.config.extra_args = vec![String::from("--timeout 5")];
  let ran = [
    "app: config",
    "app: build --no-cache",
    "app: pull --ignore-buildable",
    "app: up -d --recreate --timeout 5s",
  ];
  for (n, (command, stage)) in [
    ("config", "Compose Config"),
    ("build", "Compose Build"),
    ("pull", "Compose Pull"),
    ("up", "Compose Up"),
  ]
  .into_iter()
  .enumerate()
  {
    // `up --help`, which is checked before, has to work.
    let marker = match command {
      "up" => String::from("broken-up"),
      command => format!("fail-{command}"),
    };
    fake.set(&marker, "");
    let res = deploy(&fake, stack.clone(), &[]).await;
    assert!(!res.deployed, "{command}");
    failed(&res.logs, stage, &format!("broken {command}"));
    assert_eq!(fake.calls(), ran[..n], "{command}");
    // Komodo's from the first command which creates the project.
    assert_eq!(fake.record("app").is_some(), n > 0, "{command}");
    fake.unset(&marker);
  }
  // The project of the failed deploy isn't refused.
  assert!(fake.record("app").is_some());
  ok(&deploy(&fake, stack.clone(), &[]).await);
  assert_eq!(fake.calls(), ran);

  fake.set("config", "services: [");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, "Parse Compose Services", "parse compose");
  assert_eq!(fake.calls(), ["app: config"]);
  fake.set("config", "services: {}");

  for args in ["'open", "--timeout"] {
    stack.config.extra_args = vec![args.to_string()];
    let res = deploy(&fake, stack.clone(), &[]).await;
    assert!(!res.deployed);
    failed(&res.logs, "Compose Up", "");
    assert_eq!(fake.calls(), ["app: config"]);
  }
}

#[tokio::test]
async fn nothing_runs_when_the_host_cant_be_checked() {
  let fake = FakeIncus::start("unchecked");
  let stack = fake.stack("app");
  let stage = "Check Incus Project";

  fake.set("broken-GET-projects", "");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, stage, "it broke");
  let log = run("app", "stop").await;
  failed(&[log], "Compose Command", "it broke");
  incus_lists().await.unwrap_err();
  fake.unset("broken-GET-projects");

  fake.set("up-help", "--detach");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, stage, "too old");
  let res = pull(fake.pull(stack.clone()), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "too old");
  fake.set("up-help", "--remove-orphans");

  fake.set("fail-version", "");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, stage, "broken version");
  fake.unset("fail-version");

  let mut missing = stack.clone();
  missing.config.file_paths = vec![String::from("gone.yaml")];
  let res = deploy(&fake, missing.clone(), &[]).await;
  assert!(res.logs.iter().any(|log| !log.success));
  assert_eq!(res.missing_files.len(), 1);
  let res = pull(fake.pull(missing), &args()).await.unwrap();
  assert!(res.logs.iter().any(|log| !log.success));
  assert_eq!(res.missing_files, ["gone.yaml"]);
  assert!(fake.calls().is_empty());

  // The record has to be there before the project is.
  fake.set("root", "a file, not a directory");
  let res = deploy(&fake, stack, &[]).await;
  assert!(!res.deployed);
  assert!(res.logs.iter().any(|log| !log.success));
  assert!(!fake.path("projects/app").exists());
}

#[tokio::test]
async fn a_record_which_cant_be_written_stops_the_deploy() {
  let fake = FakeIncus::start("unwritable");
  let records = fake.path("root/incus/records");
  // The file of the record is taken by a directory which isn't empty.
  std::fs::create_dir_all(records.join("app.json/x")).unwrap();
  let res = deploy(&fake, fake.stack("app"), &[]).await;
  failed(&res.logs, "Check Incus Project", "Failed to read");
  assert!(fake.calls().is_empty());
  let log = run("app", "down").await;
  failed(&[log], "Compose Command", "Failed to read");
}

#[tokio::test]
async fn a_project_which_cant_be_created_is_told() {
  let fake = FakeIncus::start("unmarked");
  for marker in ["broken-POST-projects", "notfound-POST-projects"] {
    fake.set(marker, "");
    let res = deploy(&fake, fake.stack("app"), &[]).await;
    assert!(!res.deployed);
    failed(&res.logs, "Write Deploy Record", "Failed to create");
    // L-a: keep the record after every failed or unknown create.
    assert!(fake.record("app").is_some());
    assert_eq!(fake.calls(), ["app: config"]);
    fake.unset(marker);
  }
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  assert!(fake.record("app").is_some());
}

#[tokio::test]
async fn the_hooks_run_around_the_deploy() {
  let fake = FakeIncus::start("hooks");
  let hook = |command: &str| SystemCommand {
    path: String::new(),
    command: command.to_string(),
    shell_mode: true,
  };
  let mut stack = fake.stack("app");
  stack.config.pre_deploy = hook("echo no >&2; exit 1");
  stack.config.post_deploy = hook("echo after");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, "Pre Deploy", "no");
  assert!(fake.calls().is_empty());

  stack.config.pre_deploy = hook("echo before");
  let res = deploy(&fake, stack.clone(), &[]).await;
  ok(&res);
  let stages = res
    .logs
    .iter()
    .map(|log| log.stage.as_str())
    .collect::<Vec<_>>();
  assert_eq!(
    stages,
    ["Pre Deploy", "Compose Config", "Compose Up", "Post Deploy"]
  );
  fake.set("broken-up", "");
  let res = deploy(&fake, stack, &[]).await;
  failed(&res.logs, "Compose Up", "broken up");
}

#[tokio::test]
async fn destroy_before_deploy_takes_down_what_is_there() {
  let fake = FakeIncus::start("destroy-before");
  let mut stack = fake.stack("app");
  stack.config.destroy_before_deploy = true;
  ok(&deploy(&fake, stack.clone(), &[]).await);
  assert_eq!(fake.calls(), ["app: config", "app: up -d"]);
  ok(&deploy(&fake, stack.clone(), &[]).await);
  assert_eq!(
    fake.calls(),
    ["app: config", "app: down --remove-orphans", "app: up -d"]
  );
  ok(&deploy(&fake, stack.clone(), &["web"]).await);
  assert_eq!(
    fake.calls(),
    [
      "app: config",
      "app: down --no-deps --no-networks -- web",
      "app: up -d -- web"
    ]
  );
  fake.set("protected-web-1", "");
  let res = deploy(&fake, stack, &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Compose Down", "still there: web-1");
  assert_eq!(
    fake.calls(),
    ["app: config", "app: down --remove-orphans"]
  );
}

#[tokio::test]
async fn a_rename_moves_the_whole_project() {
  let fake = FakeIncus::start("rename");
  ok(&deploy(&fake, fake.stack("old"), &[]).await);
  let mut stack = fake.stack("new");
  stack.info.deployed_project_name = Some(String::from("old"));
  fake.calls();

  fake.set("protected-web-1", "");
  let res = deploy(&fake, stack.clone(), &[]).await;
  failed(&res.logs, "Compose Down", "still there: web-1");
  assert_eq!(
    fake.calls(),
    ["new: config", "old: down --remove-orphans"]
  );
  fake.unset("protected-web-1");

  let res = deploy(&fake, stack.clone(), &["web"]).await;
  ok(&res);
  let told = &res.logs[0];
  assert_eq!(told.stage, "Deploy All Services");
  assert_eq!(
    fake.calls(),
    ["new: config", "old: down --remove-orphans", "new: up -d"]
  );
  assert!(fake.instances("old").is_empty());
  assert_eq!(fake.instances("new").len(), 2);

  // The old project went another way.
  stack.info.deployed_project_name = Some(String::from("gone"));
  ok(&deploy(&fake, stack, &[]).await);
  assert_eq!(fake.calls(), ["new: config", "new: up -d"]);

  // Not a rename: the services are the ones asked for.
  let res = deploy(&fake, fake.stack("new"), &["web"]).await;
  ok(&res);
  assert_eq!(fake.calls(), ["new: config", "new: up -d -- web"]);
}

/// `down` of the old project reads its own files, if they are there.
#[tokio::test]
async fn a_renamed_project_is_taken_down_with_its_files() {
  let fake = FakeIncus::start("rename-files");
  let files = || std::fs::read_to_string(fake.path("files")).unwrap();
  let mut old = fake.stack("old");
  fake.set("app/old.yaml", "services: {}\n");
  old.config.file_paths = vec![String::from("old.yaml")];
  let mut new = fake.stack("new");
  new.info.deployed_project_name = Some(String::from("old"));
  // `up` doesn't get to write the files it was given.
  for (gone, expected) in
    [(false, "old.yaml"), (true, "compose.yaml")]
  {
    ok(&deploy(&fake, old.clone(), &[]).await);
    if gone {
      fake.unset("app/old.yaml");
    }
    fake.set("protected-web-1", "");
    deploy(&fake, new.clone(), &[]).await;
    assert!(files().contains(expected), "{}", files());
    fake.unset("protected-web-1");
  }
}

#[tokio::test]
async fn a_cancelled_deploy_says_what_it_left() {
  let fake = FakeIncus::start("cancel");
  fake.set("hang-up", "");
  let args = args();
  let stack = fake.stack("app");
  let id = stack.id.clone();
  let cancel = async {
    while !fake.path("hanging").exists() {
      tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    crate::deploy::cancel(&id, Some(args.id)).await.unwrap();
  };
  let (res, _) =
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
      let deploy = up(fake.up(stack.clone(), &[]), &args);
      tokio::pin!(deploy, cancel);
      // A deploy which ends by itself isn't waited on.
      tokio::select! {
        res = &mut deploy => panic!("{:#?}", res.unwrap().logs),
        _ = &mut cancel => (deploy.await, ()),
      }
    })
    .await
    .unwrap();
  let res = res.unwrap();
  assert!(!res.deployed);
  failed(&res.logs, "Compose Up", "Deploy again to bring it up");
  assert!(fake.record("app").is_some());
  fake.unset("hang-up");
  ok(&deploy(&fake, stack.clone(), &[]).await);
  // Only a cancel is told as one.
  fake.set("broken-up", "");
  let res = deploy(&fake, stack, &[]).await;
  assert!(!res.logs.last().unwrap().stderr.contains("cancelled"));
}

#[tokio::test]
async fn an_override_file_read_unasked_is_told() {
  let fake = FakeIncus::start("override");
  let mut stack = fake.stack("app");
  fake.set("app/compose.incus.yaml", "services: {}\n");
  let told = |res: &DeployStackResponse| {
    res
      .logs
      .iter()
      .any(|log| log.stage == "Incus Override File")
  };
  let res = deploy(&fake, stack.clone(), &[]).await;
  ok(&res);
  assert!(told(&res));
  stack.config.file_paths = vec![
    String::from("compose.yaml"),
    String::from("compose.incus.yaml"),
  ];
  assert!(!told(&deploy(&fake, stack, &[]).await));
}

#[tokio::test]
async fn a_pull_makes_the_project_komodos() {
  let fake = FakeIncus::start("pull");
  let stack = fake.stack("app");
  fake.set("fail-pull", "");
  let res = pull(fake.pull(stack.clone()), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "broken pull");
  fake.unset("fail-pull");
  let res = pull(fake.pull(stack), &args()).await.unwrap();
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
  assert_eq!(fake.calls(), ["app: pull --ignore-buildable"]);
  let record = fake.record("app").unwrap();
  assert_eq!(
    fake.project_config("app")["user.komodo.record"],
    json!(record.id)
  );
}

#[tokio::test]
async fn commands_run_with_the_files_of_the_deploy() {
  let fake = FakeIncus::start("lifecycle");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.calls();
  for command in ["start", "restart", "pause", "unpause"] {
    let log = run("app", command).await;
    assert!(log.success, "{log:#?}");
    assert_eq!(log.stage, "Compose Command");
    assert_eq!(fake.calls(), [format!("app: {command}")]);
  }
  let log = run("app", "stop --timeout 3 -- web").await;
  assert!(log.success, "{log:#?}");
  assert_eq!(fake.calls(), ["app: stop --timeout 3s -- web"]);
  assert_eq!(
    fake.instances("app"),
    ["db-1 Running", "web-1 Stopped"]
  );

  // It exits 0, but one is not stopped.
  fake.set("protected-db-1", "");
  let log = run("app", "stop").await;
  failed(&[log], "Compose Command", "not stopped: db-1");
  let log = run("app", "stop -- web").await;
  assert!(log.success, "{log:#?}");
  fake.unset("protected-db-1");
  for command in ["stop", "down"] {
    fake.set("broken-GET-instances", "");
    let log = run("app", command).await;
    failed(&[log], "Compose Command", "Failed to check the result");
    fake.unset("broken-GET-instances");
  }
  fake.set("fail-stop", "");
  let log = run("app", "stop").await;
  failed(&[log], "Compose Command", "broken stop");
  assert!(!run("app", "down --volumes").await.success);

  fake.unset("app/compose.yaml");
  fake.calls();
  let log = run("app", "start").await;
  failed(&[log], "Compose Command", "compose.yaml");
  assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn a_destroy_leaves_no_container() {
  let fake = FakeIncus::start("destroy");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.calls();
  let temp = || {
    fake.instance(
      "app",
      "ic-seed",
      json!({ "user.incus-compose.temp": "true" }),
    )
  };
  temp();
  let log = run("app", "down --timeout 4 -- web").await;
  assert!(log.success, "{log:#?}");
  assert_eq!(fake.calls(), ["app: down --timeout 4s -- web"]);
  // Only with the whole project.
  assert_eq!(
    fake.instances("app"),
    ["db-1 Running", "ic-seed Running"]
  );

  fake.set("protected-ic-seed", "");
  let log = run("app", "down").await;
  failed(
    &[log],
    "Compose Command",
    "ic-seed (Incus: Instance has delete protection enabled)",
  );
  fake.unset("protected-ic-seed");
  let log = run("app", "down").await;
  assert!(log.success, "{log:#?}");
  assert!(fake.instances("app").is_empty());
  // The project stays, and stays Komodo's.
  assert!(fake.record("app").is_some());
}

#[tokio::test]
async fn a_project_which_is_gone_isnt_made_again() {
  let fake = FakeIncus::start("gone");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.calls();
  fake.unset("projects/app");
  let log = run("app", "start").await;
  failed(&[log], "Compose Command", "Deploy the Stack first");
  assert!(fake.record("app").is_some());
  for _ in 0..2 {
    let log = run("app", "down").await;
    assert!(log.success, "{log:#?}");
    assert!(log.stdout.contains("Nothing to do"), "{log:#?}");
    assert!(fake.record("app").is_none());
  }
  assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn the_lists_show_the_projects_of_komodo() {
  let fake = FakeIncus::start("lists");
  fake.project("foreign", None);
  fake.service("foreign", "web");
  ok(&deploy(&fake, fake.stack("my_app"), &["web"]).await);
  fake.set(
    "images.json",
    r#"[
      {"fingerprint":"aa","project":"my-app","size":1},
      {"fingerprint":"bb","project":"foreign","size":1}
    ]"#,
  );
  let lists = incus_lists().await.unwrap();
  assert_eq!(lists.images.len(), 1);
  assert_eq!(lists.images[0].id, "aa");
  let names =
    lists.containers.iter().map(|c| &c.name).collect::<Vec<_>>();
  assert_eq!(names, ["my_app-web-1"]);
  assert_eq!(lists.projects[0].name, "my_app");
  fake.set("root/incus/records/broken.json", "{");
  incus_lists().await.unwrap_err();
}

#[tokio::test]
async fn the_configured_sidecars_reach_incus_compose() {
  let fake = FakeIncus::with_config("env", |config| {
    config.incus_sidecar_url = String::from("https://10.0.0.1:8443");
    config.incus_helper_version = String::from("1.4.2");
  });
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  let env = std::fs::read_to_string(fake.path("env")).unwrap();
  let image = "ghcr.io/lxc/incus-compose/ic-";
  for line in [
    String::from("INCUS_REMOTE=local"),
    format!("INCUS_SOCKET={}", fake.path("sock").display()),
    String::from("INCUS_COMPOSE_HEALTHD_INCUS=https://10.0.0.1:8443"),
    String::from("INCUS_COMPOSE_DNS_INCUS=https://10.0.0.1:8443"),
    format!("INCUS_COMPOSE_HEALTHD_IMAGE={image}healthd:1.4.2"),
    format!("INCUS_COMPOSE_DNS_IMAGE={image}dns:1.4.2"),
    format!("INCUS_COMPOSE_SLEEP_IMAGE={image}sleep:1.4.2"),
  ] {
    assert!(env.lines().any(|l| l == line), "{line}\n{env}");
  }
}

/// The resolvers take the Incus branch, and the rest is refused.
#[tokio::test]
async fn requests_go_to_incus() {
  let fake = FakeIncus::start("requests");
  let args = args();
  let stack = fake.stack("app");

  let res = fake.pull(stack.clone()).resolve(&args).await.unwrap();
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
  ok(&fake.up(stack, &[]).resolve(&args).await.unwrap());
  let log = ComposeExecution {
    project: String::from("app"),
    command: String::from("stop"),
  }
  .resolve(&args)
  .await
  .unwrap();
  assert!(log.success, "{log:#?}");
  assert_eq!(
    fake.calls(),
    [
      "app: pull --ignore-buildable",
      "app: config",
      "app: up -d",
      "app: stop"
    ]
  );
  let log = PruneImages {}.resolve(&args).await.unwrap();
  assert!(log.stdout.contains("Nothing was done"), "{log:#?}");

  // Not the whole poll: it makes Periphery's key, and asks the
  // internet for the public IP.
  let lists = runtime_lists().await.unwrap().unwrap();
  assert_eq!(lists.containers.len(), 2);
  let info =
    information(String::from("key"), Some(String::from("ip"))).await;
  assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
  assert_eq!(info.public_key, "key");
  assert_eq!(info.public_ip.as_deref(), Some("ip"));
  assert_eq!(
    info.container_runtime,
    komodo_client::entities::server::ContainerRuntime::Incus
  );
  assert!(info.docker_connected);
  assert!(info.container_terminals_disabled);
  assert_eq!(info.incus_version.unwrap(), "7.7");
  assert_eq!(info.incus_compose_version.unwrap(), "1.5.0");
  assert!(info.runtime_warnings.is_empty());
  assert_eq!(
    info.stats_polling_rate,
    crate::config::periphery_config().stats_polling_rate
  );

  fake.set("broken-GET-instances", "");
  let e = runtime_lists().await.unwrap().unwrap_err();
  assert!(format!("{e:#}").contains("it broke"));

  let poll = PollStatus {
    include_stats: false,
    include_docker: true,
  };
  super::check_supported(&PeripheryRequest::PollStatus(poll))
    .unwrap();
  let refused = PeripheryRequest::PruneSystem(
    periphery_client::api::PruneSystem {},
  );
  super::check_supported(&refused).unwrap_err();
  drop(fake);
  // A Docker host isn't held back.
  super::check_supported(&refused).unwrap();
}

#[tokio::test]
async fn r01_secret_in_extra_args_error() {
  let fake = FakeIncus::start("r01");
  // extra_args
  let mut stack = fake.stack("app");
  stack.config.extra_args =
    vec![String::from("--build-arg PW=it's-hunter2")];
  let mut request = fake.up(stack, &[]);
  request
    .replacers
    .push((String::from("it's-hunter2"), String::from("PW")));
  let res = up(request, &args()).await.unwrap();
  assert!(!res.deployed);
  failed(&res.logs, "Compose Up", "extra_args");
  assert!(!format!("{:?}", res.logs).contains("hunter2"));

  // build_extra_args
  let mut stack = fake.stack("app");
  stack.config.run_build = true;
  stack.config.build_extra_args =
    vec![String::from("--build-arg PW=it's-hunter2")];
  let mut request = fake.up(stack, &[]);
  request
    .replacers
    .push((String::from("it's-hunter2"), String::from("PW")));
  let res = up(request, &args()).await.unwrap();
  assert!(!res.deployed);
  failed(&res.logs, "Compose Build", "build_extra_args");
  assert!(!format!("{:?}", res.logs).contains("hunter2"));
}

#[tokio::test]
async fn r02c_a_deploy_which_ran_nothing_does_not_claim_the_name() {
  let fake = FakeIncus::start("r02c");
  let mut stack = fake.stack("app");
  stack.config.extra_args = vec![String::from("'open")];
  assert!(!deploy(&fake, stack, &[]).await.deployed);
  assert_eq!(fake.calls(), ["app: config"]);
  assert!(fake.record("app").is_none());
  fake.project("app", None);
  fake.service("app", "precious");
  let log = run("app", "down").await;
  assert!(!log.success);
  assert_eq!(
    fake.instances("app"),
    ["precious-1 Running"],
    "{log:#?}"
  );
  assert!(incus_lists().await.unwrap().containers.is_empty());
}

#[tokio::test]
async fn unmarked_record_never_claims_a_hand_made_project() {
  let fake = FakeIncus::start("unmarked-record");
  // Simulate an unmarked record left on disk (e.g. after a crash/restart).
  let records_dir = fake.path("root/incus/records");
  std::fs::create_dir_all(&records_dir).unwrap();
  let mut rec = super::record::tests::record("app");
  rec.files.directory = fake.path("app").display().to_string();
  rec.files.files =
    vec![fake.path("app/compose.yaml").display().to_string()];
  rec.files.env_files = Vec::new();
  std::fs::write(
    records_dir.join("app.json"),
    serde_json::to_vec(&rec).unwrap(),
  )
  .unwrap();
  fake.project("app", None);
  fake.service("app", "precious");
  assert!(incus_lists().await.unwrap().containers.is_empty());
  let log = run("app", "down").await;
  failed(&[log], "Compose Command", "not created by Komodo");
  assert_eq!(fake.instances("app"), ["precious-1 Running"]);
}

#[tokio::test]
async fn r03_delete_still_running_is_reported_not_done() {
  let fake = FakeIncus::start("r03");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.instance(
    "app",
    "ic-seed",
    json!({ "user.incus-compose.temp": "true" }),
  );
  fake.set("slow-ic-seed", "");
  let log = run("app", "down").await;
  assert_eq!(fake.instances("app"), ["ic-seed Running"]);
  assert!(!log.success, "{log:#?}");
  assert!(log.stderr.contains("ic-seed"), "{log:#?}");

  // If the operation timed out but a fresh list shows the instance is
  // gone, delete counts as done.
  fake.unset("slow-ic-seed");
  fake.set("slow-gone-ic-seed", "");
  let log = run("app", "down").await;
  assert!(log.success, "{log:#?}");
  assert!(fake.instances("app").is_empty());
}

#[tokio::test]
async fn r04_stop_fails_for_any_non_stopped_status() {
  let fake = FakeIncus::start("r04");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.set("protected-web-1", "");
  for (status, code) in
    [("Frozen", 110), ("Error", 112), ("Ready", 113)]
  {
    let path = fake.path("instances/app/web-1");
    let mut web: serde_json::Value =
      serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    web["status"] = json!(status);
    web["status_code"] = json!(code);
    std::fs::write(&path, web.to_string()).unwrap();
    let log = run("app", "stop").await;
    failed(&[log], "Compose Command", "not stopped: web-1");
  }
}

#[tokio::test]
async fn r05_rename_underscore_to_dash_explains_what_to_do() {
  let fake = FakeIncus::start("r05");
  ok(&deploy(&fake, fake.stack("my_app"), &[]).await);
  let mut stack = fake.stack("my-app");
  stack.info.deployed_project_name = Some(String::from("my_app"));
  let res = deploy(&fake, stack.clone(), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Check Incus Project",
    "incus project delete --force my-app",
  );
  assert!(
    res
      .logs
      .last()
      .unwrap()
      .stderr
      .contains("deletes all remaining volumes")
  );
  assert!(run("my_app", "down").await.success);
  let res = deploy(&fake, stack, &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Check Incus Project",
    "already held by compose project 'my_app'",
  );
}

#[tokio::test]
async fn r06_oneoff_left_after_down() {
  let fake = FakeIncus::start("r06");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.instance(
    "app",
    "web-run-1",
    json!({ "user.incus-compose.oneoff": "true" }),
  );
  fake.set("protected-web-run-1", "");
  let log = run("app", "down").await;
  assert_eq!(fake.instances("app"), ["web-run-1 Running"]);
  failed(&[log], "Compose Command", "still there: web-run-1");
}

#[tokio::test]
async fn r07_network_left_after_down() {
  let fake = FakeIncus::start("r07");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  // Real incus-compose networks have no user.incus-compose.managed key;
  // only managed: true and description "incus-compose: <project>:<net>".
  fake.set(
    "networks.json",
    &json!([
      { "name": "lo", "managed": false, "project": "default", "description": "", "config": {} },
      { "name": "incusbr0", "managed": true, "project": "default", "description": "", "config": {} },
      {
        "name": "other-default",
        "managed": true,
        "project": "default",
        "description": "incus-compose: other:default",
        "config": {
          "ipv4.address": "10.1.1.1/24",
          "ipv4.nat": "true"
        }
      },
      {
        "name": "app-default",
        "managed": true,
        "project": "default",
        "description": "incus-compose: app:default",
        "config": {
          "ipv4.address": "10.1.2.1/24",
          "ipv4.nat": "true"
        }
      }
    ])
    .to_string(),
  );
  let log = run("app", "down").await;
  failed(
    &[log],
    "Compose Command",
    "these networks are still there: app-default",
  );

  // A failed network list must fail the destroy, never count as "none left".
  fake.set("broken-GET-networks", "");
  let log = run("app", "down").await;
  failed(&[log], "Compose Command", "Failed to check the result");
  fake.unset("broken-GET-networks");

  // Once the project's network is gone, full destroy succeeds even
  // with host/other networks present.
  fake.set(
    "networks.json",
    &json!([
      { "name": "lo", "managed": false, "project": "default", "description": "", "config": {} },
      { "name": "incusbr0", "managed": true, "project": "default", "description": "", "config": {} },
      {
        "name": "other-default",
        "managed": true,
        "project": "default",
        "description": "incus-compose: other:default",
        "config": { "ipv4.address": "10.1.1.1/24", "ipv4.nat": "true" }
      }
    ])
    .to_string(),
  );
  let log = run("app", "down").await;
  assert!(log.success, "{log:#?}");
}

#[tokio::test]
async fn r03_delete_wait_404_checks_instance_list() {
  let fake = FakeIncus::start("r03-wait-404");
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  fake.instance(
    "app",
    "ic-seed",
    json!({ "user.incus-compose.temp": "true" }),
  );
  // Wait returns 404 while the instance is still present: must fail.
  fake.set("wait-404-ic-seed", "");
  let log = run("app", "down").await;
  assert_eq!(fake.instances("app"), ["ic-seed Running"]);
  failed(
    &[log],
    "Compose Command",
    "Incus delete operation ended, but instance is still present",
  );
  fake.unset("wait-404-ic-seed");

  // Wait returns 404 and the instance is gone: counts as done.
  fake.set("wait-404-gone-ic-seed", "");
  let log = run("app", "down").await;
  assert!(log.success, "{log:#?}");
  assert!(fake.instances("app").is_empty());
}

#[tokio::test]
async fn h1a_created_project_matches_incus_compose_config() {
  let fake = FakeIncus::start("h1a-config");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };
  let stack = stack_with_compose(
    "my_app",
    r#"
services: {}
x-incus:
  features.images: false
  features.profiles: false
  limits.memory: 2GiB
  user.komodo.record: attacker
"#,
  );
  ok(&deploy(&fake, stack, &[]).await);
  let record = fake.record("my-app").unwrap();
  let project = fake.project_json("my-app");
  assert_eq!(project["description"], json!("incus-compose: my_app"));
  assert_eq!(
    project["config"],
    json!({
      "features.images": "false",
      "features.profiles": "false",
      "limits.memory": "2GiB",
      // x-incus cannot overwrite Komodo's ownership mark.
      "user.komodo.record": record.id,
    })
  );

  // Automatic compose.incus.yaml override merges on top of compose.yaml.
  let stack = stack_with_compose(
    "override_app",
    "services: {}\nx-incus:\n  features.images: false\n  limits.memory: 1GiB\n",
  );
  fake.set(
    "app/compose.incus.yaml",
    "x-incus:\n  limits.memory: 4GiB\n",
  );
  ok(&deploy(&fake, stack, &[]).await);
  assert_eq!(
    fake.project_config("override-app")["features.images"],
    json!("false")
  );
  assert_eq!(
    fake.project_config("override-app")["limits.memory"],
    json!("4GiB")
  );
  fake.unset("app/compose.incus.yaml");

  // OVN auto-detection on an Incus 7.5+ server sets features.networks=true.
  fake.set(
    "server.json",
    r#"{"api_extensions":["gpu_physical_clique"],"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.7"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );
  ok(&deploy(&fake, fake.stack("ovn_auto"), &[]).await);
  assert_eq!(
    fake.project_config("ovn-auto")["features.networks"],
    json!("true")
  );

  // Explicit bridge driver leaves features.networks unset even on OVN.
  let stack = stack_with_compose(
    "ovn_bridge",
    "services: {}\nx-incus-compose:\n  network:\n    driver: bridge\n",
  );
  ok(&deploy(&fake, stack, &[]).await);
  assert!(
    fake
      .project_config("ovn-bridge")
      .get("features.networks")
      .is_none()
  );

  // Explicit ovn driver on a server without OVN (even with Created bridge
  // networks and ovn-supported, without br-int on non-IncusOS) fails closed.
  fake.set(
    "networks.json",
    r#"[{"name":"incusbr0","managed":true,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  fake.set("ovn-supported", "");
  let ovn_yaml =
    "services: {}\nx-incus-compose:\n  network-driver: ovn\n";
  let res =
    deploy(&fake, stack_with_compose("ovn_missing", ovn_yaml), &[])
      .await;
  assert!(!res.deployed);
  failed(&res.logs, "Write Deploy Record", "does not support OVN");
  assert!(!fake.path("projects/ovn-missing").exists());
  assert!(fake.record("ovn-missing").is_none());

  // On IncusOS, br-int is not required so the fallback OVN probe runs.
  fake.set("incus-os", "");
  ok(
    &deploy(&fake, stack_with_compose("ovn_incusos", ovn_yaml), &[])
      .await,
  );
  assert_eq!(
    fake.project_config("ovn-incusos")["features.networks"],
    json!("true")
  );
  fake.unset("incus-os");

  // Fallback OVN probe succeeds on non-IncusOS when br-int exists,
  // even if network.ovn.integration_bridge is configured as empty string.
  fake.set(
    "server.json",
    r#"{"api_extensions":["gpu_physical_clique"],"config":{"core.https_address":"10.0.0.1:8443","network.ovn.integration_bridge":""},"environment":{"server_version":"7.7"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"br-int","managed":false,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  ok(
    &deploy(&fake, stack_with_compose("ovn_probe", ovn_yaml), &[])
      .await,
  );
  assert_eq!(
    fake.project_config("ovn-probe")["features.networks"],
    json!("true")
  );
  // The temporary ic-probe-* network must be deleted after probing.
  let deleted =
    std::fs::read_to_string(fake.path("deleted-networks")).unwrap();
  assert!(
    deleted.lines().any(|n| n.starts_with("ic-probe-")),
    "{deleted}"
  );

  // Even when deleting the probe network fails, OVN probe still
  // succeeds (and warns).
  fake.set("broken-DELETE-networks", "");
  ok(
    &deploy(
      &fake,
      stack_with_compose("ovn_probe_del_err", ovn_yaml),
      &[],
    )
    .await,
  );
  assert_eq!(
    fake.project_config("ovn-probe-del-err")["features.networks"],
    json!("true")
  );
  fake.unset("broken-DELETE-networks");

  // A failed /os/1.0 request (e.g. 500) must NOT count as "not IncusOS":
  // it falls through to the OVN probe even without br-int.
  fake.set(
    "networks.json",
    r#"[{"name":"incusbr0","managed":true,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  fake.set("broken-GET-os", "");
  let client = super::client::IncusClient::new().unwrap();
  assert!(client.is_incus_os().await.is_err());
  ok(
    &deploy(&fake, stack_with_compose("ovn_os_err", ovn_yaml), &[])
      .await,
  );
  assert_eq!(
    fake.project_config("ovn-os-err")["features.networks"],
    json!("true")
  );
  fake.unset("broken-GET-os");

  // A failed network list must NOT mean "no OVN": probe_ovn falls
  // through to the POST /1.0/networks probe.
  fake.set("broken-GET-networks", "");
  ok(
    &deploy(&fake, stack_with_compose("ovn_net_err", ovn_yaml), &[])
      .await,
  );
  assert_eq!(
    fake.project_config("ovn-net-err")["features.networks"],
    json!("true")
  );
  fake.unset("broken-GET-networks");

  // A failed server request (GET /1.0) must fail closed, not act as no OVN.
  fake.set("broken-GET-server", "");
  let res = deploy(
    &fake,
    stack_with_compose("ovn_srv_err", "services: {}\n"),
    &[],
  )
  .await;
  assert!(!res.deployed);
  failed(&res.logs, "Write Deploy Record", "it broke");
  assert!(!fake.path("projects/ovn-srv-err").exists());
  assert!(fake.record("ovn-srv-err").is_none());
  fake.unset("broken-GET-server");

  // A later file without a driver must NOT reset an earlier file's driver.
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );
  let stack = stack_with_compose(
    "driver_preserved",
    "services: {}\nx-incus-compose:\n  network:\n    driver: bridge\n",
  );
  fake.set("app/compose.incus.yaml", "x-incus:\n  limits.cpu: 2\n");
  ok(&deploy(&fake, stack, &[]).await);
  assert!(
    fake
      .project_config("driver-preserved")
      .get("features.networks")
      .is_none()
  );
  // Decimal integer value is preserved as string, never empty.
  assert_eq!(
    fake.project_config("driver-preserved")["limits.cpu"],
    json!("2")
  );
  fake.unset("app/compose.incus.yaml");

  // Without the Incus 7.5 extension, OVN is forced to bridge even if
  // an OVN network exists.
  fake.set(
    "server.json",
    r#"{"api_extensions":[],"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.4"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );
  ok(
    &deploy(
      &fake,
      stack_with_compose("ovn_old_incus", ovn_yaml),
      &[],
    )
    .await,
  );
  assert!(
    fake
      .project_config("ovn-old-incus")
      .get("features.networks")
      .is_none()
  );

  // Pull also applies x-incus config when creating a new project.
  let stack = stack_with_compose(
    "pull_cfg",
    "services: {}\nx-incus:\n  features.images: false\n",
  );
  let res = pull(fake.pull(stack), &args()).await.unwrap();
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
  assert_eq!(
    fake.project_json("pull-cfg")["description"],
    json!("incus-compose: pull_cfg")
  );
  assert_eq!(
    fake.project_config("pull-cfg")["features.images"],
    json!("false")
  );
}

#[tokio::test]
async fn h1b_two_first_deploys_of_same_incus_name_do_not_lock_out_winner()
 {
  let fake = FakeIncus::start("h1b-race");
  let client = super::client::IncusClient::new().unwrap();
  let files = super::record::ComposeFiles {
    directory: fake.path("app").display().to_string(),
    files: vec![fake.path("app/compose.yaml").display().to_string()],
    env_files: Vec::new(),
  };
  let opts = super::record::ProjectCreateOptions::default();

  // Pause the first POST /1.0/projects so the two deploys truly overlap
  // in time. Without the per-project lock, the second deploy enters
  // while the project does not exist yet, overwrites the winner's
  // record on disk, and locks the winner out.
  fake.set("block-POST-projects", "");
  let client1 = super::client::IncusClient::new().unwrap();
  let files1 = files.clone();
  let opts1 = opts.clone();
  let first = tokio::spawn(async move {
    super::record::begin_deploy(
      &client1, "my_app", files1, None, &opts1,
    )
    .await
  });

  // Wait until the first deploy is inside POST /1.0/projects.
  while !fake.path("in-POST-projects").exists() {
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
  }

  // Launch the colliding deploy concurrently while the first is in flight.
  let client2 = super::client::IncusClient::new().unwrap();
  let files2 = files.clone();
  let opts2 = opts.clone();
  let second = tokio::spawn(async move {
    super::record::begin_deploy(
      &client2, "my-app", files2, None, &opts2,
    )
    .await
  });

  // Give the second deploy time to race past if the lock were missing.
  tokio::time::sleep(std::time::Duration::from_millis(60)).await;
  fake.set("release-POST-projects", "");

  let winner = first.await.unwrap().unwrap();
  let loser_err = second.await.unwrap().unwrap_err();
  assert!(
    loser_err
      .to_string()
      .contains("already held by compose project 'my_app'"),
    "{loser_err}"
  );
  // Winner's record was neither overwritten nor removed, and matches Incus.
  let stored = fake.record("my-app").unwrap();
  assert_eq!(stored.id, winner.id);
  assert_eq!(stored.project, "my_app");
  assert_eq!(
    fake.project_config("my-app")["user.komodo.record"],
    json!(winner.id)
  );
  // Winner can still deploy cleanly.
  ok(&deploy(&fake, fake.stack("my_app"), &[]).await);
  drop(client);
}

#[tokio::test]
async fn la_down_forget_takes_project_lock_during_first_deploy() {
  let fake = FakeIncus::start("la-down-lock");
  let files = super::record::ComposeFiles {
    directory: fake.path("app").display().to_string(),
    files: vec![fake.path("app/compose.yaml").display().to_string()],
    env_files: Vec::new(),
  };
  let opts = super::record::ProjectCreateOptions::default();

  fake.set("block-POST-projects", "");
  let client1 = super::client::IncusClient::new().unwrap();
  let first = tokio::spawn(async move {
    super::record::begin_deploy(
      &client1, "my_app", files, None, &opts,
    )
    .await
  });

  while !fake.path("in-POST-projects").exists() {
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
  }

  // Concurrent `down` on a project not yet in Incus calls `forget`.
  // With the shared per-project lock, `forget` waits until `begin_deploy`
  // finishes, sees the project now exists, and keeps the winner's record.
  let client2 = super::client::IncusClient::new().unwrap();
  let down_forget = tokio::spawn(async move {
    super::record::forget(&client2, "my_app").await
  });

  tokio::time::sleep(std::time::Duration::from_millis(60)).await;
  fake.set("release-POST-projects", "");

  let winner = first.await.unwrap().unwrap();
  down_forget.await.unwrap().unwrap();
  let stored = fake.record("my-app").unwrap();
  assert_eq!(stored.id, winner.id);
}

#[tokio::test]
async fn h1c_create_error_after_project_created_still_recovers() {
  let fake = FakeIncus::start("h1c-recover");
  // Fake writes the marked project and then returns 500 (simulating
  // a timeout or error after Incus created the project).
  fake.set("fail-after-create-POST-projects", "");
  let res = deploy(&fake, fake.stack("app"), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Write Deploy Record", "Failed to create");
  // The record is kept because the project may have been created.
  assert!(fake.record("app").is_some());
  fake.unset("fail-after-create-POST-projects");

  // Next deploy recovers cleanly and succeeds.
  ok(&deploy(&fake, fake.stack("app"), &[]).await);
  assert_eq!(
    fake.instances("app"),
    ["db-1 Running", "web-1 Running"]
  );

  // L-a: Even when POST fails because an unmarked project appeared
  // externally, keeping the record is safe because an unmarked project
  // is still never owned.
  fake.set("race-foreign-POST-projects", "");
  let res = deploy(&fake, fake.stack("foreign_race"), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Write Deploy Record", "Failed to create");
  assert!(fake.record("foreign-race").is_some());
  fake.unset("race-foreign-POST-projects");

  // Attempting to deploy or destroy that unmarked project is refused.
  let res = deploy(&fake, fake.stack("foreign_race"), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Check Incus Project", "not created by Komodo");
  let log = run("foreign_race", "down").await;
  failed(&[log], "Compose Command", "not created by Komodo");
}

#[tokio::test]
async fn p1_interpolation_in_x_incus_and_network_driver_is_refused() {
  let fake = FakeIncus::start("p1-interp");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };

  // Variables elsewhere in the compose file keep working.
  let stack = stack_with_compose(
    "ok_vars",
    "services:\n  web:\n    image: ${IMG:-nginx}\n    environment:\n      PASS: $$secret\n",
  );
  ok(&deploy(&fake, stack, &[]).await);

  // `$` and `$$` in x-incus or network driver are refused before writing
  // any record or creating a project, and never leak the value.
  for (project, yaml, expected_key, secret_val) in [
    (
      "p1_var",
      "services: {}\nx-incus:\n  user.owner: ${SECRET_OWNER}\n",
      "x-incus.user.owner",
      "SECRET_OWNER",
    ),
    (
      "p1_lit",
      "services: {}\nx-incus:\n  user.token: $$secret_tok\n",
      "x-incus.user.token",
      "secret_tok",
    ),
    (
      "p1_drv",
      "services: {}\nx-incus-compose:\n  network:\n    driver: ${SECRET_DRV:-bridge}\n",
      "x-incus-compose.network.driver",
      "SECRET_DRV",
    ),
    (
      "p1_flat_drv",
      "services: {}\nx-incus-compose:\n  network-driver: $$secret_drv\n",
      "x-incus-compose.network-driver",
      "secret_drv",
    ),
  ] {
    let stack = stack_with_compose(project, yaml);
    let res = deploy(&fake, stack.clone(), &[]).await;
    assert!(!res.deployed, "{project}");
    failed(&res.logs, "Parse Compose Services", expected_key);
    assert!(
      !res.logs.last().unwrap().stderr.contains(secret_val),
      "error leaked value: {:?}",
      res.logs.last()
    );
    let incus_name =
      super::record::incus_project_name(project).unwrap();
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());

    // `pull` must also refuse invalid x-incus before creating anything.
    let res = pull(fake.pull(stack), &args()).await.unwrap();
    failed(&res.logs, "Compose Pull", expected_key);
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());
  }
}

#[tokio::test]
async fn p2_ovn_host_refuses_nat_ports_driver_overrides_include_extends()
 {
  let fake = FakeIncus::start("p2-ovn");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };

  let nat_yaml = r#"
services:
  web:
    image: nginx
    ports:
      - target: 80
        published: 8080
        x-incus-compose:
          nat: true
"#;
  let include_yaml = "include:\n  - other.yaml\nservices: {}\n";
  let extends_yaml = "services:\n  web:\n    extends:\n      file: base.yaml\n      service: web\n";
  let unreadable_nat_yaml = r#"
services:
  web:
    ports:
      - target: 80
        x-incus-compose:
          nat: "${NAT_SECRET}"
"#;

  // Bridge-only host is NOT affected by any of these.
  ok(
    &deploy(&fake, stack_with_compose("br_nat", nat_yaml), &[]).await,
  );
  ok(
    &deploy(&fake, stack_with_compose("br_inc", include_yaml), &[])
      .await,
  );
  ok(
    &deploy(&fake, stack_with_compose("br_ext", extends_yaml), &[])
      .await,
  );
  let mut br_flag = stack_with_compose("br_flag", "services: {}\n");
  br_flag.config.extra_args =
    vec![String::from("--network-driver bridge")];
  ok(&deploy(&fake, br_flag, &[]).await);

  // Switch to an OVN host where projects would get features.networks=true.
  fake.set(
    "server.json",
    r#"{"api_extensions":["gpu_physical_clique"],"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.7"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );

  // Plain short-syntax port and explicit nat: false are allowed on OVN.
  let ok_ports_yaml = r#"
services:
  web:
    ports:
      - "8080:80"
      - target: 443
        published: 8443
        x-incus-compose:
          nat: false
"#;
  ok(
    &deploy(
      &fake,
      stack_with_compose("ovn_ok_ports", ok_ports_yaml),
      &[],
    )
    .await,
  );
  assert_eq!(
    fake.project_config("ovn-ok-ports")["features.networks"],
    json!("true")
  );

  // Refused on OVN before creating a project or writing a record.
  for (project, yaml, expected_substr) in [
    ("ovn_nat", nat_yaml, "nat"),
    ("ovn_inc", include_yaml, "include"),
    ("ovn_ext", extends_yaml, "extends"),
    ("ovn_unreadable", unreadable_nat_yaml, "nat"),
  ] {
    let res =
      deploy(&fake, stack_with_compose(project, yaml), &[]).await;
    assert!(!res.deployed, "{project}");
    failed(&res.logs, "Write Deploy Record", expected_substr);
    assert!(
      !res.logs.last().unwrap().stderr.contains("NAT_SECRET"),
      "leaked value"
    );
    let incus_name =
      super::record::incus_project_name(project).unwrap();
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());
  }

  // --network-driver in extra_args is refused on OVN host.
  for flag in ["--network-driver bridge", "--network-driver=bridge"] {
    let mut stack = stack_with_compose("ovn_flag", "services: {}\n");
    stack.config.extra_args = vec![String::from(flag)];
    let res = deploy(&fake, stack, &[]).await;
    assert!(!res.deployed, "{flag}");
    failed(&res.logs, "Write Deploy Record", "--network-driver");
    assert!(!fake.path("projects/ovn-flag").exists());
    assert!(fake.record("ovn-flag").is_none());
  }

  // Setting driver: bridge in compose file avoids features.networks=true,
  // so NAT ports work even on an OVN host.
  let nat_bridge_yaml = format!(
    "{nat_yaml}x-incus-compose:\n  network:\n    driver: bridge\n"
  );
  ok(
    &deploy(
      &fake,
      stack_with_compose("ovn_nat_bridge", &nat_bridge_yaml),
      &[],
    )
    .await,
  );
  assert!(
    fake
      .project_config("ovn-nat-bridge")
      .get("features.networks")
      .is_none()
  );
}

#[tokio::test]
async fn p3_ambiguous_yaml_in_x_incus_and_network_driver_is_refused()
{
  let fake = FakeIncus::start("p3-yaml");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };

  // Multi-document YAML with NO x-incus / network driver deploys fine.
  let multi_ok = "services:\n  web:\n    image: nginx\n---\nservices:\n  db:\n    image: postgres\n";
  ok(
    &deploy(&fake, stack_with_compose("multi_ok", multi_ok), &[])
      .await,
  );

  // Quoted strings that look like octals/dates/underscores are allowed.
  let quoted_ok = "services: {}\nx-incus:\n  user.mode: \"0755\"\n  user.num: \"1_000\"\n  user.date: \"2026-01-01\"\n  limits.cpu: 0\n";
  ok(
    &deploy(&fake, stack_with_compose("quoted_ok", quoted_ok), &[])
      .await,
  );
  assert_eq!(
    fake.project_config("quoted-ok")["user.mode"],
    json!("0755")
  );
  assert_eq!(
    fake.project_config("quoted-ok")["user.num"],
    json!("1_000")
  );
  assert_eq!(
    fake.project_config("quoted-ok")["user.date"],
    json!("2026-01-01")
  );
  assert_eq!(
    fake.project_config("quoted-ok")["limits.cpu"],
    json!("0")
  );

  // All unsupported P3 constructs are refused before creating a project
  // or writing a record, and never print the secret value.
  for (project, yaml, expected_substr, forbidden_val) in [
    (
      "p3_multi",
      "services: {}\n---\nx-incus:\n  limits.memory: 1GiB\n",
      "multiple YAML documents",
      "1GiB",
    ),
    (
      "p3_merge",
      "x-defaults: &d\n  user.a: secret_merge\nservices: {}\nx-incus:\n  <<: *d\n",
      "merge",
      "secret_merge",
    ),
    (
      "p3_reset",
      "services: {}\nx-incus: !reset {}\n",
      "YAML tags",
      "!reset",
    ),
    (
      "p3_std_tag",
      "services: {}\nx-incus:\n  user.a: !!str secret_tag\n",
      "YAML tags",
      "secret_tag",
    ),
    (
      "p3_octal",
      "services: {}\nx-incus:\n  user.mode: 0755\n",
      "leading-zero",
      "0755",
    ),
    (
      "p3_under",
      "services: {}\nx-incus:\n  user.count: 1_000\n",
      "underscored",
      "1_000",
    ),
    (
      "p3_float",
      "services: {}\nx-incus:\n  user.sci: 1e6\n",
      "decimal integers",
      "1e6",
    ),
    (
      "p3_null",
      "services: {}\nx-incus:\n  user.empty: null\n",
      "null",
      "user.empty: null",
    ),
    (
      "p3_date",
      "services: {}\nx-incus:\n  user.date: 2026-01-01\n",
      "bare date",
      "2026-01-01",
    ),
    (
      "p3_nonscalar",
      "services: {}\nx-incus:\n  user.nested:\n    a: secret_nested\n",
      "non-scalar",
      "secret_nested",
    ),
    (
      "p3_unknown_drv",
      "services: {}\nx-incus-compose:\n  network:\n    driver: secret_drv\n",
      "invalid network driver",
      "secret_drv",
    ),
    (
      "p3_disagree",
      "services: {}\nx-incus-compose:\n  network:\n    driver: ovn\n  network-driver: bridge\n",
      "disagree",
      "secret",
    ),
  ] {
    let res =
      deploy(&fake, stack_with_compose(project, yaml), &[]).await;
    assert!(!res.deployed, "{project}");
    failed(&res.logs, "Parse Compose Services", expected_substr);
    assert!(
      !res.logs.last().unwrap().stderr.contains(forbidden_val),
      "{project} leaked value: {:?}",
      res.logs.last()
    );
    let incus_name =
      super::record::incus_project_name(project).unwrap();
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());
  }

  // Disagreeing drivers across two files (compose.yaml + compose.incus.yaml).
  let stack = stack_with_compose(
    "p3_disagree_files",
    "services: {}\nx-incus-compose:\n  network:\n    driver: ovn\n",
  );
  fake.set(
    "app/compose.incus.yaml",
    "x-incus-compose:\n  network-driver: bridge\n",
  );
  let res = deploy(&fake, stack, &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Parse Compose Services", "disagree");
  assert!(!fake.path("projects/p3-disagree-files").exists());
  assert!(fake.record("p3-disagree-files").is_none());
  fake.unset("app/compose.incus.yaml");
}
