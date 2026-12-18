//! An Incus host for tests: an Incus API on a unix socket, and an
//! `incus-compose` (`fixtures/incus-compose`, a shell script). Both
//! work on the same files in a directory of the test, so a command
//! changes what the API answers.

use std::{
  cell::{Cell, RefCell},
  ffi::OsString,
  io::Write,
  path::Path,
  sync::Arc,
  time::Duration,
};

use axum::{
  Router,
  body::Bytes,
  http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
  response::IntoResponse,
};
use komodo_client::entities::{
  config::periphery::PeripheryConfig,
  server::ContainerRuntime,
  stack::{Stack, StackConfig},
};
use periphery_client::api::compose::{ComposePull, ComposeUp};
use serde_json::{Value, json};
use tokio::net::UnixListener;

use super::record::{self, DeployRecord};
use crate::test_dir::{TestDir, test_dir};

thread_local! {
  // `#[tokio::test]` runs the whole test on its own thread.
  static CONFIG: Cell<Option<&'static PeripheryConfig>> =
    const { Cell::new(None) };
  static INCUS_COMPOSE_CONFIG_DIR: RefCell<Option<OsString>> =
    const { RefCell::new(None) };
}

pub fn config() -> Option<&'static PeripheryConfig> {
  CONFIG.get()
}

pub fn incus_compose_config_dir() -> Option<OsString> {
  INCUS_COMPOSE_CONFIG_DIR.with(|dir| dir.borrow().clone())
}

pub struct FakeIncus {
  dir: Arc<TestDir>,
}

impl Drop for FakeIncus {
  fn drop(&mut self) {
    CONFIG.set(None);
    INCUS_COMPOSE_CONFIG_DIR.with(|dir| *dir.borrow_mut() = None);
  }
}

impl FakeIncus {
  pub fn start(name: &str) -> FakeIncus {
    Self::with_config(name, |_| {})
  }

  pub fn with_config(
    name: &str,
    change: impl FnOnce(&mut PeripheryConfig),
  ) -> FakeIncus {
    let dir = Arc::new(test_dir(name));
    for sub in ["projects", "instances", "consoles", "app"] {
      std::fs::create_dir(dir.join(sub)).unwrap();
    }
    // A link, not a copy: running a file just written can fail, when
    // another test starts a process meanwhile.
    std::os::unix::fs::symlink(
      Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/incus/fixtures/incus-compose"),
      dir.join("incus-compose"),
    )
    .unwrap();

    let mut config = PeripheryConfig {
      container_runtime: ContainerRuntime::Incus,
      root_directory: dir.join("root"),
      incus_socket: dir.join("sock"),
      incus_compose_path: dir
        .join("incus-compose")
        .display()
        .to_string(),
      ..Default::default()
    };
    change(&mut config);
    CONFIG.set(Some(Box::leak(Box::new(config))));

    let fake = FakeIncus { dir };
    fake.set("version", "incus-compose version 1.5.0");
    fake.set("up-help", "--remove-orphans");
    fake.set("services", "web db");
    fake.set("config", "services: {}\n");
    fake.set(
      "server.json",
      r#"{"config":{"core.https_address":"10.0.0.1:8443"},"environment":{"server_version":"7.7"}}"#,
    );
    let listener = UnixListener::bind(fake.dir.join("sock")).unwrap();
    let dir = fake.dir.clone();
    let app = Router::new().fallback(
      move |method: Method, uri: Uri, body: Bytes| async move {
        answer(&dir, method, uri, &body).await
      },
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    fake
  }

  pub fn path(&self, name: &str) -> std::path::PathBuf {
    self.dir.join(name)
  }

  pub fn set(&self, name: &str, contents: &str) {
    std::fs::write(self.dir.join(name), contents).unwrap();
  }

  pub fn unset(&self, name: &str) {
    std::fs::remove_file(self.dir.join(name)).unwrap();
  }

  pub fn set_incus_compose_config_dir(&self, path: Option<&Path>) {
    INCUS_COMPOSE_CONFIG_DIR.with(|dir| {
      *dir.borrow_mut() = path.map(|p| p.as_os_str().to_os_string());
    });
  }

  /// The incus-compose commands which ran since the last call,
  /// without the files they were given and the `version` checks.
  pub fn calls(&self) -> Vec<String> {
    let calls = std::fs::read_to_string(self.dir.join("calls"))
      .unwrap_or_default();
    self.set("calls", "");
    calls.lines().map(str::to_string).collect()
  }

  /// An Incus project, made by hand unless it is given a mark.
  pub fn project(&self, name: &str, mark: Option<&str>) {
    let config = match mark {
      Some(id) => json!({ "user.komodo.record": id }),
      None => json!({ "user.keep": "me" }),
    };
    self.set(
      &format!("projects/{name}"),
      &json!({ "name": name, "description": "d", "config": config })
        .to_string(),
    );
    std::fs::create_dir_all(self.dir.join("instances").join(name))
      .unwrap();
  }

  pub fn project_json(&self, name: &str) -> Value {
    let project =
      std::fs::read(self.dir.join("projects").join(name)).unwrap();
    serde_json::from_slice(&project).unwrap()
  }

  pub fn project_config(&self, name: &str) -> Value {
    self.project_json(name)["config"].take()
  }

  pub fn instance(&self, project: &str, name: &str, config: Value) {
    self.set(
      &format!("instances/{project}/{name}"),
      &json!({
        "name": name,
        "project": project,
        "status": "Running",
        "status_code": 103,
        "created_at": "2026-12-17T07:38:11.5Z",
        "last_used_at": "2026-12-17T07:38:12.000000000Z",
        "config": config,
      })
      .to_string(),
    );
  }

  /// Appends output to an instance's running ring buffer and its
  /// cumulative `console.log`, as Incus 7.7 OCI containers do.
  pub fn write_console(
    &self,
    project: &str,
    name: &str,
    bytes: &[u8],
  ) {
    let dir = self.dir.join("consoles").join(project);
    std::fs::create_dir_all(&dir).unwrap();
    for ext in ["buf", "log"] {
      let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{name}.{ext}")))
        .unwrap();
      f.write_all(bytes).unwrap();
    }
  }

  /// Replaces the running ring buffer and cumulative `console.log`
  /// separately, to simulate a >128 KiB ring-buffer overflow.
  pub fn set_console_raw(
    &self,
    project: &str,
    name: &str,
    buf: &[u8],
    file: &[u8],
  ) {
    let dir = self.dir.join("consoles").join(project);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.buf")), buf).unwrap();
    std::fs::write(dir.join(format!("{name}.log")), file).unwrap();
  }

  pub fn stop_instance(&self, project: &str, name: &str) {
    let path = self.dir.join("instances").join(project).join(name);
    let mut inst: Value =
      serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    inst["status"] = json!("Stopped");
    inst["status_code"] = json!(102);
    std::fs::write(path, inst.to_string()).unwrap();
  }

  pub fn set_instance_uuid(
    &self,
    project: &str,
    name: &str,
    uuid: &str,
    last_used_at: &str,
  ) {
    let path = self.dir.join("instances").join(project).join(name);
    let mut inst: Value =
      serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    inst["config"]["volatile.uuid"] = json!(uuid);
    inst["last_used_at"] = json!(last_used_at);
    std::fs::write(path, inst.to_string()).unwrap();
  }

  pub fn remove_instance(&self, project: &str, name: &str) {
    let _ = std::fs::remove_file(
      self.dir.join("instances").join(project).join(name),
    );
  }

  /// Every HTTP request received by FakeIncus since the last call.
  pub fn requests(&self) -> Vec<String> {
    let path = self.dir.join("requests");
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::write(&path, "");
    raw.lines().map(str::to_string).collect()
  }

  pub fn service(&self, project: &str, service: &str) {
    self.instance(
      project,
      &format!("{service}-1"),
      json!({ "user.label.incus-compose.service": service }),
    );
  }

  /// `name Status`, sorted.
  pub fn instances(&self, project: &str) -> Vec<String> {
    let mut res = read_instances(&self.dir, Some(project))
      .iter()
      .map(|i| {
        format!(
          "{} {}",
          i["name"].as_str().unwrap(),
          i["status"].as_str().unwrap()
        )
      })
      .collect::<Vec<_>>();
    res.sort();
    res
  }

  pub fn record(&self, name: &str) -> Option<DeployRecord> {
    record::all()
      .unwrap()
      .into_iter()
      .find(|record| record.incus_project == name)
  }

  /// A Stack whose files are in `app/` of the directory.
  pub fn stack(&self, project: &str) -> Stack {
    self.set("app/compose.yaml", "services: {}\n");
    Stack {
      id: format!("{project}-{}", self.dir.display()),
      name: project.to_string(),
      config: StackConfig {
        files_on_host: true,
        run_directory: self.dir.join("app").display().to_string(),
        project_name: project.to_string(),
        auto_pull: false,
        ..Default::default()
      },
      ..Default::default()
    }
  }

  pub fn up(&self, stack: Stack, services: &[&str]) -> ComposeUp {
    ComposeUp {
      stack,
      services: services.iter().map(|s| s.to_string()).collect(),
      repo: None,
      git_token: None,
      registry_token: None,
      replacers: Vec::new(),
    }
  }

  pub fn pull(&self, stack: Stack) -> ComposePull {
    ComposePull {
      stack,
      services: Vec::new(),
      repo: None,
      git_token: None,
      registry_token: None,
      replacers: Vec::new(),
      write_only: false,
    }
  }
}

fn read_instances(dir: &Path, project: Option<&str>) -> Vec<Value> {
  let mut res = Vec::new();
  for entry in std::fs::read_dir(dir.join("instances")).unwrap() {
    let path = entry.unwrap().path();
    if project.is_some_and(|project| !path.ends_with(project)) {
      continue;
    }
    for entry in std::fs::read_dir(path).unwrap() {
      let instance = std::fs::read(entry.unwrap().path()).unwrap();
      res.push(serde_json::from_slice(&instance).unwrap());
    }
  }
  res
}

/// The answers are shaped as the ones of Incus 7.7.
async fn answer(
  dir: &Path,
  method: Method,
  uri: Uri,
  body: &[u8],
) -> axum::response::Response {
  if let Ok(mut f) = std::fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(dir.join("requests"))
  {
    let _ = writeln!(f, "{method} {uri}");
  }
  let ok = |metadata: Value| {
    (
      StatusCode::OK,
      json!({ "type": "sync", "error": "", "metadata": metadata })
        .to_string(),
    )
      .into_response()
  };
  let error = |status: StatusCode, error: &str| {
    (
      status,
      json!({ "type": "error", "error": error, "metadata": null })
        .to_string(),
    )
      .into_response()
  };
  let query = uri.query().unwrap_or_default();
  let path = uri.path();
  let segments =
    path.trim_matches('/').split('/').collect::<Vec<_>>();
  // Eg. `broken-GET-instances`.
  let kind = segments.get(1).copied().unwrap_or("server");
  if dir.join(format!("broken-{method}-{kind}")).exists() {
    return error(StatusCode::INTERNAL_SERVER_ERROR, "it broke");
  }
  match (method.as_str(), segments.as_slice()) {
    ("GET", ["os", "1.0"]) => {
      if dir.join("broken-GET-os").exists() {
        error(StatusCode::INTERNAL_SERVER_ERROR, "os proxy error")
      } else if dir.join("incus-os").exists() {
        ok(json!({}))
      } else {
        error(StatusCode::BAD_REQUEST, "not IncusOS")
      }
    }
    ("GET", ["1.0"]) => {
      let server = std::fs::read(dir.join("server.json")).unwrap();
      ok(serde_json::from_slice(&server).unwrap())
    }
    ("GET", ["1.0", "projects"]) => {
      if !query.contains("recursion=1") {
        let urls = std::fs::read_dir(dir.join("projects"))
          .unwrap()
          .map(|entry| {
            let name = entry
              .unwrap()
              .file_name()
              .to_string_lossy()
              .into_owned();
            json!(format!("/1.0/projects/{name}"))
          })
          .collect();
        return ok(Value::Array(urls));
      }
      let projects = std::fs::read_dir(dir.join("projects"))
        .unwrap()
        .map(|entry| {
          let project = std::fs::read(entry.unwrap().path()).unwrap();
          serde_json::from_slice(&project).unwrap()
        })
        .collect();
      ok(Value::Array(projects))
    }
    ("POST", ["1.0", "projects"]) => {
      if dir.join("block-POST-projects").exists() {
        let _ = std::fs::remove_file(dir.join("block-POST-projects"));
        std::fs::write(dir.join("in-POST-projects"), "").unwrap();
        while !dir.join("release-POST-projects").exists() {
          tokio::time::sleep(std::time::Duration::from_millis(5))
            .await;
        }
      }
      if dir.join("notfound-POST-projects").exists() {
        return error(StatusCode::NOT_FOUND, "Not found");
      }
      let mut project =
        serde_json::from_slice::<Value>(body).unwrap();
      let name = project["name"].as_str().unwrap().to_string();
      let path = dir.join("projects").join(&name);
      if dir.join("race-foreign-POST-projects").exists() {
        std::fs::write(
          &path,
          json!({ "name": name, "description": "", "config": {} })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("instances").join(&name))
          .unwrap();
        return error(StatusCode::CONFLICT, "Project already exists");
      }
      if path.exists() {
        return error(StatusCode::CONFLICT, "Project already exists");
      }
      if project.get("description").is_none() {
        project["description"] = json!("");
      }
      std::fs::write(&path, project.to_string()).unwrap();
      std::fs::create_dir_all(dir.join("instances").join(&name))
        .unwrap();
      if dir.join("fail-after-create-POST-projects").exists() {
        return error(
          StatusCode::INTERNAL_SERVER_ERROR,
          "timed out after create",
        );
      }
      ok(json!({}))
    }
    ("GET", ["1.0", "projects", name]) => {
      match std::fs::read(dir.join("projects").join(name)) {
        Ok(project) => ok(serde_json::from_slice(&project).unwrap()),
        Err(_) => error(StatusCode::NOT_FOUND, "Project not found"),
      }
    }
    ("PATCH", ["1.0", "projects", name]) => {
      let mut project =
        serde_json::from_slice::<Value>(body).unwrap();
      project["name"] = json!(name);
      std::fs::write(
        dir.join("projects").join(name),
        project.to_string(),
      )
      .unwrap();
      ok(json!({}))
    }
    ("GET", ["1.0", "instances"]) => {
      if !query.contains("recursion=2") {
        return error(StatusCode::BAD_REQUEST, "need recursion=2");
      }
      let project = query.split('&').find_map(|pair| {
        pair.strip_prefix("project=").map(str::to_string)
      });
      if project.is_none() && !query.contains("all-projects=true") {
        return error(StatusCode::BAD_REQUEST, "which project?");
      }
      ok(Value::Array(read_instances(dir, project.as_deref())))
    }
    ("GET", ["1.0", "networks"]) => {
      if !query.contains("recursion=1")
        || (!query.contains("all-projects=true")
          && !query
            .split('&')
            .any(|pair| pair.starts_with("project=")))
      {
        return error(
          StatusCode::BAD_REQUEST,
          "need recursion=1 and project or all-projects",
        );
      }
      let networks = std::fs::read(dir.join("networks.json"))
        .map(|networks| serde_json::from_slice(&networks).unwrap());
      ok(networks.unwrap_or_else(|_| json!([])))
    }
    ("POST", ["1.0", "networks"]) => {
      if dir.join("ovn-supported").exists() {
        ok(json!({}))
      } else {
        error(StatusCode::BAD_REQUEST, "OVN is not configured")
      }
    }
    ("DELETE", ["1.0", "networks", name]) => {
      let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("deleted-networks"))
        .unwrap();
      writeln!(file, "{name}").unwrap();
      ok(json!({}))
    }
    ("GET", ["1.0", "instances", name, "console"]) => {
      let project = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("project="))
        .unwrap_or("default");
      let slow = dir.join(format!("console-slow-{project}-{name}"));
      if let Ok(ms) = std::fs::read_to_string(&slow) {
        let ms = ms.trim().parse::<u64>().unwrap_or(500);
        tokio::time::sleep(Duration::from_millis(ms)).await;
      }
      if dir.join(format!("console-404-{project}-{name}")).exists() {
        return error(StatusCode::NOT_FOUND, "Instance not found");
      }
      let err500 = dir.join(format!("console-500-{project}-{name}"));
      if let Ok(msg) = std::fs::read_to_string(&err500) {
        let msg = if msg.trim().is_empty() {
          "console error"
        } else {
          msg.trim()
        };
        return error(StatusCode::INTERNAL_SERVER_ERROR, msg);
      }
      let inst_path = dir.join("instances").join(project).join(name);
      let Ok(raw_inst) = std::fs::read(&inst_path) else {
        return error(StatusCode::NOT_FOUND, "Instance not found");
      };
      let inst: Value = serde_json::from_slice(&raw_inst).unwrap();
      let stopped = inst["status_code"].as_u64() == Some(102);
      let console_dir = dir.join("consoles").join(project);
      let mut headers = HeaderMap::new();
      if stopped {
        let bytes =
          std::fs::read(console_dir.join(format!("{name}.log")))
            .unwrap_or_default();
        headers.insert(
          header::CONTENT_TYPE,
          HeaderValue::from_static("application/octet-stream"),
        );
        let disp = format!(
          "inline;filename=/var/log/incus/{project}_{name}/console.log"
        );
        headers.insert(
          header::CONTENT_DISPOSITION,
          HeaderValue::from_str(&disp).unwrap(),
        );
        (StatusCode::OK, headers, bytes).into_response()
      } else {
        let buf_path = console_dir.join(format!("{name}.buf"));
        let bytes = std::fs::read(&buf_path).unwrap_or_default();
        if bytes.is_empty() {
          headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
          );
          (StatusCode::OK, headers, Vec::<u8>::new()).into_response()
        } else {
          let _ = std::fs::write(&buf_path, b"");
          headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
          );
          headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("inline;filename="),
          );
          (StatusCode::OK, headers, bytes).into_response()
        }
      }
    }
    ("GET", ["1.0", "images"]) => {
      if !query.contains("recursion=1")
        || !query.contains("all-projects=true")
      {
        return error(
          StatusCode::BAD_REQUEST,
          "need recursion=1 and all-projects=true",
        );
      }
      let images = std::fs::read(dir.join("images.json"))
        .map(|images| serde_json::from_slice(&images).unwrap());
      ok(images.unwrap_or_else(|_| json!([])))
    }
    ("DELETE", ["1.0", "instances", name]) => {
      let project = query.strip_prefix("project=").unwrap();
      let path = dir.join("instances").join(project).join(name);
      // Incus answers at once, and tells the result in the operation.
      let protected = dir.join(format!("protected-{name}")).exists();
      let slow = dir.join(format!("slow-{name}")).exists();
      let slow_gone = dir.join(format!("slow-gone-{name}")).exists();
      let wait_404 = dir.join(format!("wait-404-{name}")).exists();
      let wait_404_gone =
        dir.join(format!("wait-404-gone-{name}")).exists();
      if !path.exists() {
        return error(StatusCode::NOT_FOUND, "Instance not found");
      }
      if !protected && !slow && !wait_404 {
        std::fs::remove_file(path).unwrap();
      }
      let id = if protected {
        "failed"
      } else if slow || slow_gone {
        "slow"
      } else if wait_404 || wait_404_gone {
        "notfound"
      } else {
        "done"
      };
      ok(
        json!({ "id": id, "status": "Running", "status_code": 103, "err": "" }),
      )
    }
    ("GET", ["1.0", "operations", id, "wait"]) => {
      let timeout = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("timeout="))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
      if timeout == 0 {
        return ok(json!({
          "id": id,
          "status": "Running",
          "status_code": 103,
          "err": "",
        }));
      }
      match *id {
        "failed" => ok(json!({
          "id": id,
          "status": "Failure",
          "status_code": 400,
          "err": "Instance has delete protection enabled",
        })),
        "slow" => ok(json!({
          "id": id,
          "status": "Running",
          "status_code": 103,
          "err": "",
        })),
        "notfound" => {
          error(StatusCode::NOT_FOUND, "Operation not found")
        }
        _ => ok(json!({
          "id": id,
          "status": "Success",
          "status_code": 200,
          "err": "",
        })),
      }
    }
    _ => error(StatusCode::NOT_FOUND, "not found"),
  }
}
