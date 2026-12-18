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
async fn h1a_bridge_project_creation_and_ovn_refusal() {
  let fake = FakeIncus::start("h1a-ovn");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };

  // Bridge-only host: creates project with description, features.profiles
  // and user.komodo.record (no features.networks).
  ok(&deploy(&fake, fake.stack("bridge_app"), &[]).await);
  let record = fake.record("bridge-app").unwrap();
  assert_eq!(
    fake.project_json("bridge-app")["description"],
    json!("incus-compose: bridge_app")
  );
  assert_eq!(
    fake.project_config("bridge-app"),
    json!({
      "features.profiles": "true",
      "user.komodo.record": record.id,
    })
  );

  // Pull on a bridge-only host also creates the marked project.
  let res = pull(fake.pull(fake.stack("pull_bridge")), &args())
    .await
    .unwrap();
  assert!(res.logs.iter().all(|log| log.success), "{:#?}", res.logs);
  let pull_rec = fake.record("pull-bridge").unwrap();
  assert_eq!(
    fake.project_json("pull-bridge")["description"],
    json!("incus-compose: pull_bridge")
  );
  assert_eq!(
    fake.project_config("pull-bridge"),
    json!({
      "features.profiles": "true",
      "user.komodo.record": pull_rec.id,
    })
  );

  // Incus 7.5+ server with only bridge networks (no br-int on non-IncusOS)
  // is a bridge-only host and deploys normally.
  fake.set(
    "server.json",
    r#"{"api_extensions":["gpu_physical_clique"],"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.7"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"incusbr0","managed":true,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  fake.set("ovn-supported", "");
  ok(&deploy(&fake, fake.stack("br_only_75"), &[]).await);
  assert!(
    fake
      .project_config("br-only-75")
      .get("features.networks")
      .is_none()
  );

  // OVN host (existing Created OVN network): refuses up, partial up, and
  // pull before creating anything or writing a record.
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );
  let res = deploy(&fake, fake.stack("ovn_up"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  assert!(!fake.path("projects/ovn-up").exists());
  assert!(fake.record("ovn-up").is_none());

  let res = deploy(&fake, fake.stack("ovn_partial"), &["web"]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  assert!(!fake.path("projects/ovn-partial").exists());
  assert!(fake.record("ovn-partial").is_none());

  let res = pull(fake.pull(fake.stack("ovn_pull")), &args())
    .await
    .unwrap();
  failed(&res.logs, "Compose Pull", "OVN networks are not supported");
  assert!(!fake.path("projects/ovn-pull").exists());
  assert!(fake.record("ovn-pull").is_none());

  // Even on an already-owned project, redeploy, partial deploy and pull
  // refuse once the host reports OVN.
  let res = deploy(&fake, fake.stack("bridge_app"), &["web"]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  let res = pull(fake.pull(fake.stack("bridge_app")), &args())
    .await
    .unwrap();
  failed(&res.logs, "Compose Pull", "OVN networks are not supported");

  // On IncusOS, br-int is not required so the fallback OVN probe runs
  // and refuses the deploy.
  fake.set(
    "networks.json",
    r#"[{"name":"incusbr0","managed":true,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  fake.set("incus-os", "");
  let res = deploy(&fake, fake.stack("ovn_incusos"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  assert!(!fake.path("projects/ovn-incusos").exists());
  assert!(fake.record("ovn-incusos").is_none());

  // N2: When the OVN probe (POST /1.0/networks) returns an error (e.g. 500),
  // up and pull must fail closed with a clear message, creating neither
  // project nor record.
  fake.set("broken-POST-networks", "");
  let res = deploy(&fake, fake.stack("ovn_probe_err"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "Failed to probe OVN support",
  );
  assert!(!fake.path("projects/ovn-probe-err").exists());
  assert!(fake.record("ovn-probe-err").is_none());
  let res =
    pull(fake.pull(fake.stack("ovn_probe_err_pull")), &args())
      .await
      .unwrap();
  failed(&res.logs, "Compose Pull", "Failed to probe OVN support");
  assert!(!fake.path("projects/ovn-probe-err-pull").exists());
  assert!(fake.record("ovn-probe-err-pull").is_none());
  fake.unset("broken-POST-networks");

  // On a bridge-only IncusOS host where POST /1.0/networks returns 400
  // ("OVN is not configured"), deploy succeeds.
  fake.unset("ovn-supported");
  ok(&deploy(&fake, fake.stack("br_incusos"), &[]).await);
  assert!(
    fake
      .project_config("br-incusos")
      .get("features.networks")
      .is_none()
  );
  fake.set("ovn-supported", "");
  fake.unset("incus-os");

  // Fallback OVN probe on non-IncusOS when br-int exists refuses deploy
  // and cleans up the temporary ic-probe-* network.
  fake.set(
    "server.json",
    r#"{"api_extensions":["gpu_physical_clique"],"config":{"core.https_address":"10.0.0.1:8443","network.ovn.integration_bridge":""},"environment":{"server_version":"7.7"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"br-int","managed":false,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  let res = deploy(&fake, fake.stack("ovn_probe"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  assert!(!fake.path("projects/ovn-probe").exists());
  assert!(fake.record("ovn-probe").is_none());
  let deleted =
    std::fs::read_to_string(fake.path("deleted-networks")).unwrap();
  assert!(
    deleted.lines().any(|n| n.starts_with("ic-probe-")),
    "{deleted}"
  );

  // Even when deleting the probe network fails, OVN probe still detects
  // OVN and refuses (and warns).
  fake.set("broken-DELETE-networks", "");
  let res = deploy(&fake, fake.stack("ovn_probe_del_err"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "OVN networks are not supported",
  );
  fake.unset("broken-DELETE-networks");

  // A failed /os/1.0 request (e.g. 500) must fail closed, not count as
  // "not IncusOS".
  fake.set(
    "networks.json",
    r#"[{"name":"incusbr0","managed":true,"project":"default","type":"bridge","status":"Created","config":{}}]"#,
  );
  fake.set("broken-GET-os", "");
  let client = super::client::IncusClient::new().unwrap();
  assert!(client.is_incus_os().await.is_err());
  let res = deploy(&fake, fake.stack("ovn_os_err"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "Failed to probe OVN support",
  );
  assert!(!fake.path("projects/ovn-os-err").exists());
  assert!(fake.record("ovn-os-err").is_none());
  fake.unset("broken-GET-os");

  // A failed network list must fail closed, not count as "no OVN".
  fake.set("broken-GET-networks", "");
  let res = deploy(&fake, fake.stack("ovn_net_err"), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Write Deploy Record",
    "Failed to probe OVN support",
  );
  assert!(!fake.path("projects/ovn-net-err").exists());
  assert!(fake.record("ovn-net-err").is_none());
  fake.unset("broken-GET-networks");

  // A failed server request (GET /1.0) must fail closed, not act as no OVN.
  fake.set("broken-GET-server", "");
  let res = deploy(
    &fake,
    stack_with_compose(
      "ovn_srv_err",
      "services: {}
",
    ),
    &[],
  )
  .await;
  assert!(!res.deployed);
  failed(&res.logs, "Write Deploy Record", "it broke");
  assert!(!fake.path("projects/ovn-srv-err").exists());
  assert!(fake.record("ovn-srv-err").is_none());
  fake.unset("broken-GET-server");

  // Without the Incus 7.5 extension, OVN is not used by incus-compose,
  // so deploys succeed even if an OVN network exists.
  fake.set(
    "server.json",
    r#"{"api_extensions":[],"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.4"}}"#,
  );
  fake.set(
    "networks.json",
    r#"[{"name":"ovn0","managed":true,"project":"default","type":"ovn","status":"Created","config":{}}]"#,
  );
  ok(&deploy(&fake, fake.stack("ovn_old_incus"), &[]).await);
  assert!(
    fake
      .project_config("ovn-old-incus")
      .get("features.networks")
      .is_none()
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

  // Pause the first POST /1.0/projects so the two deploys truly overlap
  // in time. Without the per-project lock, the second deploy enters
  // while the project does not exist yet, overwrites the winner's
  // record on disk, and locks the winner out.
  fake.set("block-POST-projects", "");
  let client1 = super::client::IncusClient::new().unwrap();
  let files1 = files.clone();
  let first = tokio::spawn(async move {
    super::record::begin_deploy(&client1, "my_app", files1, None)
      .await
  });

  // Wait until the first deploy is inside POST /1.0/projects.
  while !fake.path("in-POST-projects").exists() {
    assert!(
      !first.is_finished(),
      "first deploy finished before POST /1.0/projects"
    );
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
  }

  // Launch the colliding deploy concurrently while the first is in flight.
  let client2 = super::client::IncusClient::new().unwrap();
  let files2 = files.clone();
  let second = tokio::spawn(async move {
    super::record::begin_deploy(&client2, "my-app", files2, None)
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

  fake.set("block-POST-projects", "");
  let client1 = super::client::IncusClient::new().unwrap();
  let first = tokio::spawn(async move {
    super::record::begin_deploy(&client1, "my_app", files, None).await
  });

  while !fake.path("in-POST-projects").exists() {
    assert!(
      !first.is_finished(),
      "first deploy finished before POST /1.0/projects"
    );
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
async fn r4_project_settings_refused_and_ordinary_stacks_deploy() {
  let fake = FakeIncus::start("r4-refuse");
  let stack_with_compose = |project: &str, yaml: &str| {
    let stack = fake.stack(project);
    fake.set("app/compose.yaml", yaml);
    stack
  };

  // Ordinary Stacks deploy on a bridge host: variables, empty x-incus,
  // empty network-driver, aliases outside driver settings, non-ASCII (L1),
  // JSON compose (L2b), MAC addresses & dates & !important (L2c),
  // multi-doc without x-incus, NAT ports / include / extends.
  for (project, yaml) in [
    (
      "ok_vars",
      "services:
  web:
    image: ${IMG:-nginx}
    environment:
      PASS: $$secret
",
    ),
    (
      "ok_empty_xincus",
      "services: {}
x-incus:
",
    ),
    (
      "ok_empty_xincus_map",
      "services: {}
x-incus: {}
",
    ),
    (
      "ok_empty_drv",
      "services: {}\nx-incus-compose:\n  network-driver: \"\"\n",
    ),
    (
      "ok_alias_other",
      "x-h: &h
  user.a: ok
services: {}
x-incus-compose:
  network: {}
  healthd:
    x-incus: *h
",
    ),
    (
      "ok_cafe",
      "{name: café, services: {web: {image: nginx}}}
",
    ),
    ("ok_json", r#"{"services": {"web": {"image": "nginx"}}}"#),
    (
      "ok_mac_date",
      "services:
  web:
    image: nginx
    mac_address: 00:16:3e:11:22:33
    environment:
      RELEASE: 2026-01-01 release
      NOTE: warning, !important
",
    ),
    (
      "ok_multi",
      "services:
  web:
    image: nginx
---
services:
  db:
    image: postgres
",
    ),
    (
      "ok_nat_bridge",
      "services:
  web:
    image: nginx
    ports:
      - target: 80
        published: 8080
        x-incus-compose:
          nat: true
",
    ),
  ] {
    ok(&deploy(&fake, stack_with_compose(project, yaml), &[]).await);
  }

  // Every refusal is checked on up, partial deploy, and pull, before
  // writing a record or creating a project, and never leaks values.
  for (project, yaml, expected_key, secret_val) in [
    (
      "r4_xincus",
      "services: {}
x-incus:
  limits.memory: secret_mem
",
      "x-incus",
      "secret_mem",
    ),
    (
      "r4_xincus_m1",
      "services: {}
x-incus:
  user.a: &v 0755
",
      "x-incus",
      "0755",
    ),
    (
      "r4_xincus_case",
      "services: {}
X-Incus:
  user.a: secret_case
",
      "X-Incus",
      "secret_case",
    ),
    (
      "r4_xincus_cafe",
      "{name: café, x-incus: {user.a: secret_cafe}, services: {}}
",
      "x-incus",
      "secret_cafe",
    ),
    (
      "r4_xincus_json",
      r#"{"services": {}, "x-incus": {"user.a": "secret_json"}}"#,
      "x-incus",
      "secret_json",
    ),
    (
      "r4_root_merge",
      "x-base: &b
  x-incus:
    user.a: secret_merged
<<: *b
services: {}
",
      "x-incus",
      "secret_merged",
    ),
    (
      "r4_drv_nested",
      "services: {}
x-incus-compose:
  Network:
    Driver: secret_drv
",
      "x-incus-compose.Network.Driver",
      "secret_drv",
    ),
    (
      "r4_drv_flat",
      "services: {}
X-Incus-Compose:
  Network-Driver: secret_flat
",
      "X-Incus-Compose.Network-Driver",
      "secret_flat",
    ),
    (
      "r4_drv_merge",
      "x-base: &b
  x-incus-compose:
    network:
      driver: secret_mdrv
<<: *b
services: {}
",
      "x-incus-compose.network.driver",
      "secret_mdrv",
    ),
    // N1: nested merge keys (two-level anchors, inline, merge list,
    // inside x-incus-compose, inside network).
    (
      "r5_nested_anchor",
      "x-a: &a
  x-incus:
    user.a: secret_nested_anchor
x-b: &b
  <<: *a
<<: *b
services: {}
",
      "x-incus",
      "secret_nested_anchor",
    ),
    (
      "r5_nested_inline",
      "<<:
  <<:
    x-incus:
      user.a: secret_nested_inline
services: {}
",
      "x-incus",
      "secret_nested_inline",
    ),
    (
      "r5_nested_list",
      "x-a: &a
  x-incus:
    user.a: secret_nested_list
x-b: &b
  <<: [*a]
<<: [*b]
services: {}
",
      "x-incus",
      "secret_nested_list",
    ),
    (
      "r5_nested_ic_drv",
      "x-a: &a
  network:
    driver: ovn
x-b: &b
  <<: *a
services: {}
x-incus-compose:
  <<: *b
",
      "x-incus-compose.network.driver",
      "ovn",
    ),
    (
      "r5_nested_net_drv",
      "x-a: &a
  driver: ovn
x-b: &b
  <<: *a
services: {}
x-incus-compose:
  network:
    <<: *b
",
      "x-incus-compose.network.driver",
      "ovn",
    ),
  ] {
    let stack = stack_with_compose(project, yaml);
    let incus_name =
      super::record::incus_project_name(project).unwrap();

    // Full up
    let res = deploy(&fake, stack.clone(), &[]).await;
    assert!(!res.deployed, "{project}");
    failed(&res.logs, "Parse Compose Services", expected_key);
    assert!(
      !res.logs.last().unwrap().stderr.contains(secret_val),
      "{project} leaked value: {:?}",
      res.logs.last()
    );
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());

    // Partial deploy
    let res = deploy(&fake, stack.clone(), &["web"]).await;
    assert!(!res.deployed, "{project} partial");
    failed(&res.logs, "Parse Compose Services", expected_key);
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());

    // Pull
    let res = pull(fake.pull(stack), &args()).await.unwrap();
    failed(&res.logs, "Compose Pull", expected_key);
    assert!(
      !res.logs.last().unwrap().stderr.contains(secret_val),
      "{project} pull leaked value: {:?}",
      res.logs.last()
    );
    assert!(!fake.path(&format!("projects/{incus_name}")).exists());
    assert!(fake.record(&incus_name).is_none());
  }

  // Automatic compose.incus.yaml override setting x-incus is also refused
  // on up, partial deploy, and pull (including on an already-owned project).
  let stack = stack_with_compose(
    "r4_override",
    "services: {}
",
  );
  ok(&deploy(&fake, stack.clone(), &[]).await);
  fake.set(
    "app/compose.incus.yaml",
    "x-incus:
  limits.memory: secret_override
",
  );
  let res = deploy(&fake, stack.clone(), &["web"]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Parse Compose Services", "compose.incus.yaml");
  assert!(
    !res.logs.last().unwrap().stderr.contains("secret_override")
  );
  let res = pull(fake.pull(stack), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "compose.incus.yaml");
  assert!(
    !res.logs.last().unwrap().stderr.contains("secret_override")
  );
  fake.unset("app/compose.incus.yaml");
}

#[tokio::test]
async fn r5_config_dir_and_unreadable_files_refused_by_up_and_pull() {
  let fake = FakeIncus::start("r5-cfg-unreadable");
  let conf = fake.path("ic-conf");
  std::fs::create_dir_all(&conf).unwrap();
  fake.set_incus_compose_config_dir(Some(&conf));

  // N3(a): up (full and partial) and pull read local_pre.yaml from
  // INCUS_COMPOSE_CONFIG_DIR and refuse before creating project/record.
  std::fs::write(
    conf.join("local_pre.yaml"),
    "x-incus:\n  user.secret: secret_pre\n",
  )
  .unwrap();
  let stack = fake.stack("r5_pre");
  let res = deploy(&fake, stack.clone(), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Parse Compose Services", "local_pre.yaml");
  assert!(!res.logs.last().unwrap().stderr.contains("secret_pre"));
  assert!(!fake.path("projects/r5-pre").exists());
  assert!(fake.record("r5-pre").is_none());

  let res = deploy(&fake, stack.clone(), &["web"]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Parse Compose Services", "local_pre.yaml");
  assert!(!fake.path("projects/r5-pre").exists());
  assert!(fake.record("r5-pre").is_none());

  let res = pull(fake.pull(stack), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "local_pre.yaml");
  assert!(!res.logs.last().unwrap().stderr.contains("secret_pre"));
  assert!(!fake.path("projects/r5-pre").exists());
  assert!(fake.record("r5-pre").is_none());
  std::fs::remove_file(conf.join("local_pre.yaml")).unwrap();

  // N3(a): local_post.yaml with network driver is also refused by up and pull.
  std::fs::write(
    conf.join("local_post.yaml"),
    "x-incus-compose:\n  network-driver: secret_post\n",
  )
  .unwrap();
  let stack = fake.stack("r5_post");
  let res = deploy(&fake, stack.clone(), &[]).await;
  assert!(!res.deployed);
  failed(&res.logs, "Parse Compose Services", "local_post.yaml");
  assert!(!res.logs.last().unwrap().stderr.contains("secret_post"));
  assert!(!fake.path("projects/r5-post").exists());
  assert!(fake.record("r5-post").is_none());

  let res = pull(fake.pull(stack), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "local_post.yaml");
  assert!(!res.logs.last().unwrap().stderr.contains("secret_post"));
  assert!(!fake.path("projects/r5-post").exists());
  assert!(fake.record("r5-post").is_none());
  std::fs::remove_file(conf.join("local_post.yaml")).unwrap();
  fake.set_incus_compose_config_dir(None);

  // N3(b): an unreadable override file is not silently ignored by up or pull.
  let stack = fake.stack("r5_unreadable");
  std::fs::create_dir_all(fake.path("app/compose.incus.yaml"))
    .unwrap();
  let res = deploy(&fake, stack.clone(), &[]).await;
  assert!(!res.deployed);
  failed(
    &res.logs,
    "Parse Compose Services",
    "Failed to read compose file",
  );
  assert!(!fake.path("projects/r5-unreadable").exists());
  assert!(fake.record("r5-unreadable").is_none());

  let res = pull(fake.pull(stack), &args()).await.unwrap();
  failed(&res.logs, "Compose Pull", "Failed to read compose file");
  assert!(!fake.path("projects/r5-unreadable").exists());
  assert!(fake.record("r5-unreadable").is_none());
  std::fs::remove_dir(fake.path("app/compose.incus.yaml")).unwrap();
}

#[tokio::test]
async fn inspect_container_resolves_owned_and_refuses_foreign_and_errors()
 {
  use komodo_client::entities::docker::container::ContainerStateStatusEnum;
  use periphery_client::api::container::InspectContainer;

  let fake = FakeIncus::start("inspect-flow");
  let res = deploy(&fake, fake.stack("my_app"), &[]).await;
  ok(&res);

  // Give web-1 full metadata (UUID, image, env, labels, mounts, network, state).
  fake.set(
    "instances/my-app/web-1",
    &json!({
      "name": "web-1",
      "project": "my-app",
      "status": "Running",
      "status_code": 103,
      "created_at": "2026-12-17T07:38:11.5Z",
      "config": {
        "volatile.uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "volatile.base_image": "deadbeef",
        "user.image_alias": "nginx:alpine",
        "user.label.incus-compose.service": "web",
        "user.label.app": "frontend",
        "environment.PORT": "8080",
        "oci.entrypoint": "nginx -g 'daemon off;'",
        "limits.memory": "256MiB",
      },
      "expanded_devices": {
        "root": { "type": "disk", "path": "/", "pool": "default" },
        "data": { "type": "disk", "path": "/data", "pool": "default", "source": "vol-data" },
        "eth0": { "type": "nic", "name": "eth0", "network": "my-app-default" },
        "http": { "type": "proxy", "listen": "tcp:0.0.0.0:8080", "connect": "tcp:127.0.0.1:80" }
      },
      "state": {
        "pid": 1234,
        "started_at": "2026-12-17T07:38:12Z",
        "network": {
          "eth0": {
            "hwaddr": "00:16:3e:11:22:33",
            "addresses": [
              { "family": "inet", "address": "10.0.0.5", "netmask": "24", "scope": "global" }
            ]
          }
        }
      }
    })
    .to_string(),
  );

  // Foreign project (no deploy record).
  fake.project("foreign", None);
  fake.instance(
    "foreign",
    "secret-1",
    json!({
      "volatile.uuid": "ffffffff-0000-0000-0000-000000000000",
      "user.label.incus-compose.service": "secret",
    }),
  );

  // Inspect through the full PeripheryRequest::InspectContainer path.
  let by_name = InspectContainer {
    name: String::from("my_app-web-1"),
  }
  .resolve(&args())
  .await
  .unwrap();
  let by_uuid = InspectContainer {
    name: String::from("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
  }
  .resolve(&args())
  .await
  .unwrap();
  assert_eq!(by_name, by_uuid);
  assert_eq!(by_name.name.as_deref(), Some("my_app-web-1"));
  assert_eq!(by_name.path.as_deref(), Some("nginx"));
  assert_eq!(by_name.args, ["-g", "daemon off;"]);
  assert_eq!(
    by_name.state.as_ref().unwrap().status,
    ContainerStateStatusEnum::Running
  );
  assert_eq!(by_name.state.as_ref().unwrap().pid, Some(1234));
  assert_eq!(by_name.mounts.len(), 1);
  assert_eq!(by_name.mounts[0].destination.as_deref(), Some("/data"));
  assert_eq!(by_name.config.as_ref().unwrap().env, ["PORT=8080"]);
  assert_eq!(
    by_name.host_config.as_ref().unwrap().memory,
    Some(256 * 1024 * 1024)
  );

  // Foreign project is refused by both name and UUID.
  for target in
    ["foreign-secret-1", "ffffffff-0000-0000-0000-000000000000"]
  {
    let e = InspectContainer {
      name: String::from(target),
    }
    .resolve(&args())
    .await
    .unwrap_err();
    assert!(e.to_string().contains("was not found"), "{e}");
  }

  // Empty name fails closed.
  let e = InspectContainer {
    name: String::from(" "),
  }
  .resolve(&args())
  .await
  .unwrap_err();
  assert!(e.to_string().contains("required"), "{e}");

  // Incus API failures propagate cleanly (fail closed).
  fake.set("broken-GET-instances", "");
  let e = InspectContainer {
    name: String::from("my_app-web-1"),
  }
  .resolve(&args())
  .await
  .unwrap_err();
  assert!(format!("{e:#}").contains("it broke"), "{e:#}");
  fake.unset("broken-GET-instances");

  fake.set("broken-GET-projects", "");
  let e = InspectContainer {
    name: String::from("my_app-web-1"),
  }
  .resolve(&args())
  .await
  .unwrap_err();
  assert!(format!("{e:#}").contains("it broke"), "{e:#}");
  fake.unset("broken-GET-projects");

  // Corrupt deploy record fails closed (record::all() error branch).
  fake.set("root/incus/records/broken.json", "{");
  InspectContainer {
    name: String::from("my_app-web-1"),
  }
  .resolve(&args())
  .await
  .unwrap_err();
}

#[tokio::test]
async fn one_off_run_passes_0600_override_file_and_cleans_up() {
  use std::{collections::HashMap, path::PathBuf};

  let fake = FakeIncus::start("one-off-ok");
  let stack = fake.stack("my_app");
  let mut req = fake.run(stack, "web");
  req.command =
    Some(vec![String::from("-c"), String::from("echo hello")]);
  req.no_tty = Some(true);
  req.no_deps = Some(true);
  req.service_ports = Some(true);
  req.workdir = Some(String::from("/work"));
  req.user = Some(String::from("1000:1000"));
  req.entrypoint = Some(String::from("/bin/sh"));
  req.env = Some(HashMap::from([
    (String::from("API_SECRET"), String::from("pa$sword_123")),
    (String::from("PLAIN"), String::from("ok")),
  ]));
  req
    .replacers
    .push((String::from("pa$sword_123"), String::from("API_SECRET")));

  // Dispatches through ComposeRun::resolve when incus::enabled().
  let log = req.resolve(&args()).await.unwrap();
  assert!(log.success, "{log:#?}");
  assert_eq!(log.stage, "Compose Run");
  assert!(log.stdout.contains("one-off ok"), "{log:#?}");

  // No secret in argv (calls), process env, or returned log.
  let calls = fake.calls();
  assert_eq!(
    calls,
    [
      "my_app: run --rm --no-tty --no-deps --service-ports --workdir /work --user 1000:1000 --entrypoint /bin/sh -- web -c echo hello"
    ]
  );
  assert!(!calls.join("\n").contains("pa$sword_123"));
  assert!(!calls.join("\n").contains("-e "));
  let child_env = std::fs::read_to_string(fake.path("env")).unwrap();
  assert!(!child_env.contains("pa$sword_123"), "{child_env}");
  assert!(!log.command.contains("pa$sword_123"), "{log:#?}");
  assert!(!log.stdout.contains("pa$sword_123"), "{log:#?}");
  assert!(!log.stderr.contains("pa$sword_123"), "{log:#?}");

  // Override file had mode 600 inside a 700 dir, with `$` escaped as `$$`.
  assert_eq!(
    std::fs::read_to_string(fake.path("run-env-mode"))
      .unwrap()
      .trim(),
    "600"
  );
  assert_eq!(
    std::fs::read_to_string(fake.path("run-env-dir-mode"))
      .unwrap()
      .trim(),
    "700"
  );
  let contents =
    std::fs::read_to_string(fake.path("run-env-contents")).unwrap();
  assert!(contents.contains("pa$$sword_123"), "{contents}");
  assert!(contents.contains("PLAIN: ok"), "{contents}");

  // Temporary file and its parent directory were removed after success.
  let temp_path = PathBuf::from(
    std::fs::read_to_string(fake.path("run-env-path")).unwrap(),
  );
  assert!(
    !temp_path.exists(),
    "temp file left behind: {temp_path:?}"
  );
  assert!(
    !temp_path.parent().unwrap().exists(),
    "temp dir left behind: {:?}",
    temp_path.parent()
  );

  // Deploy record and marked Incus project were created.
  let record = fake.record("my-app").unwrap();
  assert_eq!(record.project, "my_app");
  assert_eq!(
    fake.project_config("my-app")["user.komodo.record"],
    json!(record.id)
  );
}

#[tokio::test]
async fn one_off_run_cleans_up_temp_file_after_failure_and_cancel() {
  use std::{collections::HashMap, path::PathBuf, time::Duration};

  // 1. Failure after incus-compose read the override file.
  let fake = FakeIncus::start("one-off-fail-cancel");
  fake.set("fail-run-after", "");
  let mut req = fake.run(fake.stack("fail_app"), "web");
  req.env = Some(HashMap::from([(
    String::from("SECRET"),
    String::from("s3cr$t"),
  )]));
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert!(log.stderr.contains("run failed"), "{log:#?}");
  let fail_path = PathBuf::from(
    std::fs::read_to_string(fake.path("run-env-path")).unwrap(),
  );
  assert!(!fail_path.exists(), "temp file left after failure");
  assert!(
    !fail_path.parent().unwrap().exists(),
    "temp dir left after failure"
  );
  fake.unset("fail-run-after");
  fake.unset("run-env-path");

  // 2. Cancel (drop the future while incus-compose run is in progress).
  fake.set("hang-run", "");
  let mut req = fake.run(fake.stack("cancel_app"), "web");
  req.env = Some(HashMap::from([(
    String::from("SECRET"),
    String::from("cancel$val"),
  )]));
  let handle =
    tokio::spawn(
      async move { super::compose::run(req, &args()).await },
    );
  let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
  while !fake.path("hanging").exists() {
    assert!(
      tokio::time::Instant::now() < deadline,
      "timed out waiting for hang-run"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  let cancel_path = PathBuf::from(
    std::fs::read_to_string(fake.path("run-env-path")).unwrap(),
  );
  assert!(
    cancel_path.exists(),
    "temp file should exist while incus-compose is running"
  );
  handle.abort();
  let _ = handle.await;
  assert!(!cancel_path.exists(), "temp file left after cancel");
  assert!(
    !cancel_path.parent().unwrap().exists(),
    "temp dir left after cancel"
  );
}

#[tokio::test]
async fn one_off_run_refuses_detach_and_all_invalid_inputs() {
  use std::collections::HashMap;

  let fake = FakeIncus::start("one-off-refusals");

  // 1. --rm with -d / --detach is refused with a clear message.
  let mut req = fake.run(fake.stack("det_app"), "web");
  req.detach = Some(true);
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Compose Run");
  assert!(log.stderr.contains("--rm"), "{log:#?}");
  assert!(log.stderr.contains("-d"), "{log:#?}");
  assert!(fake.calls().is_empty());
  assert!(fake.record("det-app").is_none());

  // 2. Empty service name is refused.
  let req = fake.run(fake.stack("empty_svc"), "");
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Compose Run");
  assert!(log.stderr.contains("Service name"), "{log:#?}");
  assert!(fake.calls().is_empty());

  // 3. Unsupported stack setting (compose wrapper / registry account).
  let mut stack = fake.stack("wrap_app");
  stack.config.compose_cmd_wrapper =
    String::from("sops [[COMPOSE_COMMAND]]");
  let log = super::compose::run(fake.run(stack, "web"), &args())
    .await
    .unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Check Stack");
  assert!(log.stderr.contains("wrapper"), "{log:#?}");
  assert!(fake.calls().is_empty());

  // 4. Invalid env variable name fails closed without leaking value.
  let mut req = fake.run(fake.stack("bad_env"), "web");
  req.env = Some(HashMap::from([(
    String::from("BAD KEY"),
    String::from("never_leak_me"),
  )]));
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Write Run Env");
  assert!(log.stderr.contains("Invalid run env"), "{log:#?}");
  assert!(!log.stderr.contains("never_leak_me"), "{log:#?}");
  assert!(fake.calls().is_empty());

  // 5. Foreign Incus project is refused and left untouched.
  fake.project("foreign-app", None);
  let req = fake.run(fake.stack("foreign_app"), "web");
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Check Incus Project");
  assert!(
    log.stderr.contains("was not created by Komodo"),
    "{log:#?}"
  );
  assert_eq!(
    fake.project_config("foreign-app"),
    json!({ "user.keep": "me" })
  );
  assert!(fake.calls().is_empty());

  // 6. Compose file with top-level x-incus is refused before creating project.
  let stack = fake.stack("xincus_run");
  fake.set(
    "app/compose.yaml",
    "services:\n  web:\n    image: busybox\nx-incus:\n  user.a: secret_val\n",
  );
  let log = super::compose::run(fake.run(stack, "web"), &args())
    .await
    .unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Check Incus Project");
  assert!(log.stderr.contains("x-incus"), "{log:#?}");
  assert!(!log.stderr.contains("secret_val"), "{log:#?}");
  assert!(!fake.path("projects/xincus-run").exists());
  assert!(fake.record("xincus-run").is_none());

  // 7. Empty env map does not write any override file.
  let mut req = fake.run(fake.stack("no_env_app"), "web");
  req.env = Some(HashMap::new());
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(log.success, "{log:#?}");
  assert!(!fake.path("run-env-path").exists());

  // 8. Uses current configured project name (project_name(true)), not
  // a stale deployed project name from stack.info.
  let mut renamed = fake.stack("new_run_proj");
  renamed.info.deployed_project_name =
    Some(String::from("old_run_proj"));
  let log = super::compose::run(fake.run(renamed, "web"), &args())
    .await
    .unwrap();
  assert!(log.success, "{log:#?}");
  assert_eq!(
    fake.calls().last().unwrap(),
    "new_run_proj: run --rm -- web"
  );
  assert!(fake.record("new-run-proj").is_some());
  assert!(fake.record("old-run-proj").is_none());
}

#[tokio::test]
async fn one_off_run_pull_runs_before_run_and_stops_on_pull_failure()
{
  use std::collections::HashMap;

  let fake = FakeIncus::start("one-off-pull");

  // Pull succeeds, then run executes.
  let mut req = fake.run(fake.stack("pull_ok"), "web");
  req.pull = Some(true);
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(log.success, "{log:#?}");
  assert_eq!(
    fake.calls(),
    [
      "pull_ok: pull --ignore-buildable -- web",
      "pull_ok: run --rm -- web",
    ]
  );

  // Pull fails: run does not execute and no override file is written.
  fake.set("broken-pull", "");
  let mut req = fake.run(fake.stack("pull_fail"), "web");
  req.pull = Some(true);
  req.env =
    Some(HashMap::from([(String::from("K"), String::from("V"))]));
  let log = super::compose::run(req, &args()).await.unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Compose Pull");
  assert!(fake.calls().is_empty());
  assert!(!fake.path("run-env-path").exists());
}

#[tokio::test]
async fn one_off_run_fails_closed_when_prepare_stack_fails() {
  let fake = FakeIncus::start("one-off-prepare-fail");
  let mut stack = fake.stack("prep_fail");
  // Non-existent files_on_host run_directory with repo/file failure:
  // Use UI-defined file mode with an unwriteable run_directory (a regular file).
  let blocker = fake.path("not-a-dir");
  std::fs::write(&blocker, "x").unwrap();
  stack.config.files_on_host = false;
  stack.config.run_directory = blocker.display().to_string();
  stack.config.file_contents = String::from("services: {}\n");
  let log = super::compose::run(fake.run(stack, "web"), &args())
    .await
    .unwrap();
  assert!(!log.success, "{log:#?}");
  assert_eq!(log.stage, "Write Stack");
  assert!(
    log
      .stderr
      .contains("Failed to write Stack before compose run"),
    "{log:#?}"
  );
  assert!(fake.calls().is_empty());
}
