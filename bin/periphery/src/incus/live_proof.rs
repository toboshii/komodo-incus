//! Live proof against a real Incus host and real `incus-compose`.
//!
//! Run inside a throwaway VM (never the shared `incus-test` VM) with:
//! ```sh
//! PERIPHERY_CONTAINER_RUNTIME=incus \
//! PERIPHERY_ROOT_DIRECTORY=/tmp/komodo-live-proof/root \
//! PERIPHERY_INCUS_SOCKET=/var/lib/incus/unix.socket \
//! PERIPHERY_INCUS_COMPOSE_PATH=/usr/local/bin/incus-compose \
//! PERIPHERY_INCUS_HELPER_VERSION=1.4.2 \
//! cargo test --locked -p komodo_periphery live_proof_pr11_round4 -- --ignored --nocapture
//! ```

use std::{path::Path, process::Command, sync::Arc};

use komodo_client::entities::stack::{Stack, StackConfig};
use periphery_client::api::compose::{ComposeExecution, ComposeUp};
use tokio::sync::Barrier;
use uuid::Uuid;

use super::{
  client::IncusClient,
  compose::{execute, up},
  lists::incus_lists,
  record::{self, ComposeFiles},
};
use crate::api::Args;

fn args() -> Args {
  Args {
    core: String::from("live-proof"),
    id: Uuid::new_v4(),
  }
}

fn stack(dir: &Path, project: &str) -> Stack {
  Stack {
    id: format!("live-{project}"),
    name: project.to_string(),
    config: StackConfig {
      files_on_host: true,
      run_directory: dir.display().to_string(),
      project_name: project.to_string(),
      auto_pull: false,
      ..Default::default()
    },
    ..Default::default()
  }
}

fn up_req(stack: Stack) -> ComposeUp {
  ComposeUp {
    stack,
    services: Vec::new(),
    repo: None,
    git_token: None,
    registry_token: None,
    replacers: Vec::new(),
  }
}

fn incus_cmd(args: &[&str]) -> String {
  let out = Command::new("incus")
    .args(args)
    .output()
    .expect("failed to run incus");
  assert!(
    out.status.success(),
    "incus {:?} failed: {}",
    args,
    String::from_utf8_lossy(&out.stderr)
  );
  String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
#[ignore]
async fn live_proof_pr11_round4() {
  let base = Path::new("/tmp/komodo-live-proof");
  let _ = std::fs::remove_dir_all(base);
  std::fs::create_dir_all(base).unwrap();

  let basic_yaml = "services:\n  web:\n    image: docker.io/library/busybox:latest\n    command: [\"sh\", \"-c\", \"sleep 300\"]\n";
  let xincus_yaml = "services:\n  web:\n    image: docker.io/library/busybox:latest\n    command: [\"sh\", \"-c\", \"sleep 300\"]\nx-incus:\n  user.test: secret_xincus_val\n";

  println!("=== Compose file (normal) ===\n{basic_yaml}");
  println!("=== Compose file (x-incus refusal) ===\n{xincus_yaml}");

  let client = IncusClient::new().unwrap();

  // -----------------------------------------------------------------
  // 1. Normal deploy & destroy + H1 (marked project, foreign refused)
  // -----------------------------------------------------------------
  println!(
    "=== 1. Normal deploy, H1 project config, and destroy ==="
  );
  let basic_dir = base.join("basic");
  std::fs::create_dir_all(&basic_dir).unwrap();
  std::fs::write(basic_dir.join("compose.yaml"), basic_yaml).unwrap();

  let res = up(up_req(stack(&basic_dir, "live_basic")), &args())
    .await
    .unwrap();
  assert!(res.deployed, "normal deploy failed: {:#?}", res.logs);
  let proj_show = incus_cmd(&["project", "show", "live-basic"]);
  println!("{proj_show}");
  assert!(
    proj_show.contains("description: 'incus-compose: live_basic'")
      || proj_show
        .contains("description: \"incus-compose: live_basic\"")
      || proj_show.contains("description: incus-compose: live_basic")
  );
  assert!(proj_show.contains("features.profiles: \"true\""));
  assert!(proj_show.contains("user.komodo.record:"));

  let lists = incus_lists().await.unwrap();
  assert!(
    lists
      .containers
      .iter()
      .any(|c| c.name == "live_basic-web-1"),
    "expected live_basic-web-1 in {:?}",
    lists.containers
  );
  println!(
    "PASS: normal deploy created marked project and running container"
  );

  let down_log = execute(ComposeExecution {
    project: String::from("live_basic"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  assert!(down_log.success, "normal destroy failed: {down_log:#?}");
  assert!(client.instances("live-basic").await.unwrap().is_empty());
  println!(
    "PASS: normal destroy removed all instances and project networks"
  );

  // H1: Foreign unmarked project is refused on up and down.
  incus_cmd(&["project", "create", "live-foreign"]);
  let foreign_res =
    up(up_req(stack(&basic_dir, "live_foreign")), &args())
      .await
      .unwrap();
  assert!(!foreign_res.deployed);
  let foreign_err = &foreign_res.logs.last().unwrap().stderr;
  assert!(
    foreign_err.contains("not created by Komodo"),
    "{foreign_err}"
  );
  let foreign_down = execute(ComposeExecution {
    project: String::from("live_foreign"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  assert!(!foreign_down.success);
  assert!(
    foreign_down.stderr.contains("not created by Komodo"),
    "{foreign_down:#?}"
  );
  println!(
    "PASS: H1 foreign unmarked project refused on up and down"
  );

  // -----------------------------------------------------------------
  // 2. H1-b: Concurrent first deploys of live_race and live-race
  // -----------------------------------------------------------------
  println!(
    "=== 2. H1-b concurrent first deploys (live_race vs live-race) ==="
  );
  let race_files = ComposeFiles {
    directory: basic_dir.display().to_string(),
    files: vec![basic_dir.join("compose.yaml").display().to_string()],
    env_files: Vec::new(),
  };
  let barrier = Arc::new(Barrier::new(2));
  let b1 = barrier.clone();
  let f1 = race_files.clone();
  let t1 = tokio::spawn(async move {
    let c = IncusClient::new().unwrap();
    b1.wait().await;
    record::begin_deploy(&c, "live_race", f1, None).await
  });
  let b2 = barrier.clone();
  let f2 = race_files.clone();
  let t2 = tokio::spawn(async move {
    let c = IncusClient::new().unwrap();
    b2.wait().await;
    record::begin_deploy(&c, "live-race", f2, None).await
  });
  let (r1, r2) = tokio::join!(t1, t2);
  let (r1, r2) = (r1.unwrap(), r2.unwrap());
  let (winner, loser_err) = match (r1, r2) {
    (Ok(w), Err(e)) | (Err(e), Ok(w)) => (w, e),
    other => {
      panic!("expected exactly one winner and one loser: {other:?}")
    }
  };
  println!("H1-b winner={} loser_err={loser_err:#}", winner.project);
  assert!(
    loser_err
      .to_string()
      .contains("already held by compose project"),
    "{loser_err:#}"
  );
  let stored = record::all()
    .unwrap()
    .into_iter()
    .find(|r| r.incus_project == "live-race")
    .unwrap();
  assert_eq!(stored.id, winner.id);
  let race_proj = client.project("live-race").await.unwrap().unwrap();
  assert_eq!(
    race_proj.config.get("user.komodo.record"),
    Some(&winner.id)
  );
  println!("PASS: H1-b concurrent first deploys serialized cleanly");

  // -----------------------------------------------------------------
  // 3. M1: Remaining managed project network fails full down
  // -----------------------------------------------------------------
  println!("=== 3. M1 remaining managed project network ===");
  let m1_res = up(up_req(stack(&basic_dir, "live_m1")), &args())
    .await
    .unwrap();
  assert!(m1_res.deployed, "{:#?}", m1_res.logs);
  incus_cmd(&[
    "network",
    "create",
    "live-m1-extra",
    "--type=bridge",
    "ipv4.address=auto",
    "ipv6.address=none",
  ]);
  incus_cmd(&["network", "set", "live-m1-extra", "user.test=1"]);
  // Set description matching real incus-compose managed project network.
  let net_yaml = incus_cmd(&["network", "show", "live-m1-extra"]);
  let updated_net_yaml = net_yaml.replace(
    "description: \"\"",
    "description: \"incus-compose: live_m1:extra\"",
  );
  let mut child = Command::new("incus")
    .args(["network", "edit", "live-m1-extra"])
    .stdin(std::process::Stdio::piped())
    .spawn()
    .unwrap();
  use std::io::Write;
  child
    .stdin
    .as_mut()
    .unwrap()
    .write_all(updated_net_yaml.as_bytes())
    .unwrap();
  assert!(child.wait().unwrap().success());

  let m1_down_fail = execute(ComposeExecution {
    project: String::from("live_m1"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  println!(
    "M1 down with remaining network: success={} stderr={}",
    m1_down_fail.success, m1_down_fail.stderr
  );
  assert!(!m1_down_fail.success);
  assert!(
    m1_down_fail
      .stderr
      .contains("these networks are still there: live-m1-extra"),
    "{m1_down_fail:#?}"
  );

  incus_cmd(&["network", "delete", "live-m1-extra"]);
  let m1_down_ok = execute(ComposeExecution {
    project: String::from("live_m1"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  assert!(m1_down_ok.success, "{m1_down_ok:#?}");
  println!(
    "PASS: M1 detected remaining project network and succeeded once removed"
  );

  // -----------------------------------------------------------------
  // 4. M2: Protected temporary instance fails down until unprotected
  // -----------------------------------------------------------------
  println!(
    "=== 4. M2 delete_instance verification on protected temp instance ==="
  );
  let m2_res = up(up_req(stack(&basic_dir, "live_m2")), &args())
    .await
    .unwrap();
  assert!(m2_res.deployed, "{:#?}", m2_res.logs);
  incus_cmd(&[
    "init",
    "--empty",
    "ic-temp-m2",
    "--project",
    "live-m2",
    "-s",
    "default",
    "-c",
    "user.incus-compose.temp=true",
    "-c",
    "security.protection.delete=true",
  ]);
  let m2_down_fail = execute(ComposeExecution {
    project: String::from("live_m2"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  println!(
    "M2 down with protected temp instance: success={} stderr={}",
    m2_down_fail.success, m2_down_fail.stderr
  );
  assert!(!m2_down_fail.success);
  assert!(
    m2_down_fail.stderr.contains("ic-temp-m2"),
    "{m2_down_fail:#?}"
  );

  incus_cmd(&[
    "config",
    "unset",
    "ic-temp-m2",
    "security.protection.delete",
    "--project",
    "live-m2",
  ]);
  let m2_down_ok = execute(ComposeExecution {
    project: String::from("live_m2"),
    command: String::from("down --remove-orphans"),
  })
  .await;
  assert!(m2_down_ok.success, "{m2_down_ok:#?}");
  assert!(client.instances("live-m2").await.unwrap().is_empty());
  println!(
    "PASS: M2 failed on protected temp instance and deleted it once unprotected"
  );

  // -----------------------------------------------------------------
  // 5. Refusal of top-level x-incus before creating anything
  // -----------------------------------------------------------------
  println!(
    "=== 5. Refusal of x-incus before creating project or record ==="
  );
  let xincus_dir = base.join("xincus");
  std::fs::create_dir_all(&xincus_dir).unwrap();
  std::fs::write(xincus_dir.join("compose.yaml"), xincus_yaml)
    .unwrap();
  let x_res = up(up_req(stack(&xincus_dir, "live_xincus")), &args())
    .await
    .unwrap();
  assert!(!x_res.deployed);
  let x_err = &x_res.logs.last().unwrap().stderr;
  println!("x-incus refusal stderr={x_err}");
  assert!(x_err.contains("compose.yaml"), "{x_err}");
  assert!(x_err.contains("x-incus"), "{x_err}");
  assert!(!x_err.contains("secret_xincus_val"), "{x_err}");
  assert!(
    client.project("live-xincus").await.unwrap().is_none(),
    "project live-xincus must not be created"
  );
  assert!(
    !record::all()
      .unwrap()
      .iter()
      .any(|r| r.incus_project == "live-xincus"),
    "deploy record for live-xincus must not be written"
  );
  println!(
    "PASS: x-incus refused with no project or deploy record created"
  );
}
