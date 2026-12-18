//! The parts of the Incus REST API Periphery uses, over the unix
//! socket of the daemon.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, anyhow};
use futures_util::StreamExt;
use reqwest::{Method, StatusCode, header::CONTENT_DISPOSITION};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};

use super::config;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
pub const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONSOLE_BYTES: usize = 4 * 1024 * 1024;

pub struct IncusClient(reqwest::Client);

impl IncusClient {
  /// For the socket in the config. Doesn't connect yet.
  pub fn new() -> anyhow::Result<IncusClient> {
    Self::for_socket(&config().incus_socket)
  }

  fn for_socket(socket: &Path) -> anyhow::Result<IncusClient> {
    reqwest::Client::builder()
      .unix_socket(socket)
      .timeout(REQUEST_TIMEOUT)
      .build()
      .map(IncusClient)
      .context("Failed to create the Incus client")
  }

  pub async fn server(&self) -> anyhow::Result<IncusServer> {
    self.get("/1.0").await
  }

  /// Every project on the host, also the ones which aren't Komodo's.
  pub async fn projects(&self) -> anyhow::Result<Vec<IncusProject>> {
    self.get("/1.0/projects?recursion=1").await
  }

  /// None when there is no project of this name.
  pub async fn project(
    &self,
    name: &str,
  ) -> anyhow::Result<Option<IncusProject>> {
    self
      .request(
        Method::GET,
        &format!("/1.0/projects/{}", urlencoding::encode(name)),
        None,
      )
      .await
  }

  /// Creates a project with the given description and config (which
  /// includes the deploy record mark). Fails if the project already
  /// exists or Incus returns 404.
  pub async fn create_project(
    &self,
    name: &str,
    description: &str,
    config: &HashMap<String, String>,
  ) -> anyhow::Result<()> {
    self
      .request::<serde_json::Value>(
        Method::POST,
        "/1.0/projects",
        Some(serde_json::json!({
          "name": name,
          "description": description,
          "config": config,
        })),
      )
      .await?
      .with_context(|| {
        format!("Incus has no /1.0/projects ({name})")
      })?;
    Ok(())
  }

  /// Every network across all projects, including host interfaces.
  pub async fn all_networks(
    &self,
  ) -> anyhow::Result<Vec<IncusNetwork>> {
    self
      .get("/1.0/networks?recursion=1&all-projects=true")
      .await
  }

  /// Whether the server runs IncusOS, by probing incusd's `/os/1.0`
  /// proxy (400 or 404 means not IncusOS).
  pub async fn is_incus_os(&self) -> anyhow::Result<bool> {
    let response = self
      .0
      .request(Method::GET, "http://incus/os/1.0")
      .send()
      .await
      .with_context(|| {
        format!(
          "Failed to reach Incus at {}",
          config().incus_socket.display()
        )
      })?;
    let status = response.status();
    if status.is_success() {
      Ok(true)
    } else if matches!(
      status,
      StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
    ) {
      Ok(false)
    } else {
      Err(anyhow!("GET /os/1.0 ({status})"))
    }
  }

  /// Whether the server supports OVN networks, matching incus-compose's
  /// `probeOVN`, but failing closed on probe errors.
  pub async fn probe_ovn(
    &self,
    server: &IncusServer,
  ) -> anyhow::Result<bool> {
    if !server.has_incus_75() {
      return Ok(false);
    }
    let networks = self
      .all_networks()
      .await
      .context("Failed to probe OVN support on Incus host")?;
    if networks
      .iter()
      .any(|n| n.network_type == "ovn" && n.status == "Created")
    {
      return Ok(true);
    }
    if !self
      .is_incus_os()
      .await
      .context("Failed to probe OVN support on Incus host")?
    {
      let bridge = server
        .config
        .get("network.ovn.integration_bridge")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("br-int");
      if !networks.iter().any(|n| n.name == bridge) {
        return Ok(false);
      }
    }
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let probe_name = format!("ic-probe-{}", &suffix[..6]);
    let response = self
      .0
      .request(
        Method::POST,
        "http://incus/1.0/networks?project=default",
      )
      .json(&serde_json::json!({
        "name": probe_name,
        "type": "ovn",
        "config": {
          "network": "none",
        },
      }))
      .send()
      .await
      .with_context(|| {
        format!(
          "Failed to probe OVN support: could not reach Incus at {}",
          config().incus_socket.display()
        )
      })?;
    let status = response.status();
    if status == StatusCode::BAD_REQUEST {
      return Ok(false);
    }
    if !status.is_success() {
      return Err(anyhow!(
        "Failed to probe OVN support on Incus host: POST /1.0/networks ({status})"
      ));
    }
    let body = response
      .bytes()
      .await
      .context("Failed to read the Incus OVN probe response")?;
    parse_response::<serde_json::Value>(&body)
      .context("Failed to probe OVN support on Incus host")?;
    if let Err(e) = self
      .request::<serde_json::Value>(
        Method::DELETE,
        &format!(
          "/1.0/networks/{}?project=default",
          urlencoding::encode(&probe_name)
        ),
        None,
      )
      .await
    {
      tracing::warn!(
        network = %probe_name,
        "Failed to delete OVN probe network | {e:#}"
      );
    }
    Ok(true)
  }

  /// The networks visible in one project.
  pub async fn networks(
    &self,
    project: &str,
  ) -> anyhow::Result<Vec<IncusNetwork>> {
    self
      .get(&format!(
        "/1.0/networks?recursion=1&project={}",
        urlencoding::encode(project)
      ))
      .await
  }

  /// The instances of every project, with their state.
  pub async fn all_instances(
    &self,
  ) -> anyhow::Result<Vec<IncusInstance>> {
    self
      .get("/1.0/instances?recursion=2&all-projects=true")
      .await
  }

  /// The instances of one project, with their state.
  pub async fn instances(
    &self,
    project: &str,
  ) -> anyhow::Result<Vec<IncusInstance>> {
    self
      .get(&format!(
        "/1.0/instances?recursion=2&project={}",
        urlencoding::encode(project)
      ))
      .await
  }

  /// Deletes a stopped instance, and waits for the result.
  pub async fn delete_instance(
    &self,
    project: &str,
    name: &str,
  ) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Operation {
      id: String,
      #[serde(default)]
      status: String,
      #[serde(default)]
      status_code: u32,
      #[serde(default)]
      err: String,
    }
    let Some(operation) = self
      .request::<Operation>(
        Method::DELETE,
        &format!(
          "/1.0/instances/{}?project={}",
          urlencoding::encode(name),
          urlencoding::encode(project)
        ),
        None,
      )
      .await?
    else {
      return Ok(());
    };
    // Below the request timeout. None when it is done and forgotten.
    let done = self
      .request::<Operation>(
        Method::GET,
        &format!(
          "/1.0/operations/{}/wait?timeout=15",
          urlencoding::encode(&operation.id)
        ),
        None,
      )
      .await?;
    match done {
      Some(done) if !done.err.is_empty() => {
        Err(anyhow!("Incus: {}", done.err))
      }
      // 200 is Incus's Success status code.
      Some(done) if done.status_code == 200 => Ok(()),
      other => {
        let still_there = self
          .instances(project)
          .await?
          .iter()
          .any(|instance| instance.name == name);
        if !still_there {
          return Ok(());
        }
        match other {
          Some(done) => Err(anyhow!(
            "Incus delete did not finish (status: {}, code: {})",
            done.status,
            done.status_code
          )),
          None => Err(anyhow!(
            "Incus delete operation ended, but instance is still present"
          )),
        }
      }
    }
  }

  /// The images of every project.
  pub async fn all_images(&self) -> anyhow::Result<Vec<IncusImage>> {
    self.get("/1.0/images?recursion=1&all-projects=true").await
  }

  /// Drains a running instance's ring buffer or reads a stopped
  /// instance's `console.log` (`from_file = true`). `None` on 404.
  pub async fn console_log(
    &self,
    project: &str,
    name: &str,
    timeout: Duration,
  ) -> Result<Option<ConsoleLog>, ConsoleLogError> {
    let path = format!(
      "/1.0/instances/{}/console?project={}",
      urlencoding::encode(name),
      urlencoding::encode(project)
    );
    let response = self
      .0
      .get(format!("http://incus{path}"))
      .timeout(timeout)
      .send()
      .await
      .with_context(|| {
        format!(
          "Failed to reach Incus at {}",
          config().incus_socket.display()
        )
      })
      .map_err(ConsoleLogError::Other)?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
      return Ok(None);
    }
    let from_file = response
      .headers()
      .get(CONTENT_DISPOSITION)
      .and_then(|v| v.to_str().ok())
      .is_some_and(disposition_has_filename);
    if !status.is_success() {
      let body = response
        .bytes()
        .await
        .context("Failed to read the Incus console error response")
        .map_err(ConsoleLogError::Other)?;
      let err = match parse_response::<serde_json::Value>(&body) {
        Err(e) => e,
        Ok(_) => anyhow!("HTTP {status}"),
      };
      let msg = format!("GET {path} ({status}): {err:#}");
      // Only Incus's own 500 "connection refused" (monitor socket
      // starting/stopping), never a failure to reach incus_socket.
      if status == StatusCode::INTERNAL_SERVER_ERROR
        && err.to_string().contains("connection refused")
      {
        return Err(ConsoleLogError::MonitorRefused(msg));
      }
      return Err(ConsoleLogError::Other(anyhow!(msg)));
    }
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
      let chunk = chunk
        .context("Failed to read the Incus console response")
        .map_err(ConsoleLogError::Other)?;
      let remaining = MAX_CONSOLE_BYTES.saturating_sub(bytes.len());
      if chunk.len() > remaining {
        bytes.extend_from_slice(&chunk[..remaining]);
        truncated = true;
        break;
      }
      bytes.extend_from_slice(&chunk);
    }
    Ok(Some(ConsoleLog {
      bytes,
      from_file,
      truncated,
    }))
  }

  async fn get<T: DeserializeOwned>(
    &self,
    path: &str,
  ) -> anyhow::Result<T> {
    self
      .request(Method::GET, path, None)
      .await?
      .with_context(|| format!("Incus has no {path}"))
  }

  /// The `metadata` of the answer, None for a 404.
  async fn request<T: DeserializeOwned>(
    &self,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
  ) -> anyhow::Result<Option<T>> {
    // The host is ignored on a unix socket.
    let mut request = self
      .0
      .request(method.clone(), format!("http://incus{path}"));
    if let Some(body) = body {
      request = request.json(&body);
    }
    let response = request.send().await.with_context(|| {
      format!(
        "Failed to reach Incus at {}",
        config().incus_socket.display()
      )
    })?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
      return Ok(None);
    }
    let body = response
      .bytes()
      .await
      .context("Failed to read the Incus response")?;
    parse_response(&body)
      .with_context(|| format!("{method} {path} ({status})"))
      .map(Some)
  }
}

fn parse_response<T: DeserializeOwned>(
  body: &[u8],
) -> anyhow::Result<T> {
  #[derive(Deserialize)]
  struct Response {
    #[serde(default)]
    error: String,
    #[serde(default)]
    metadata: serde_json::Value,
  }
  let response = serde_json::from_slice::<Response>(body)
    .context("Incus answered something else than expected")?;
  if !response.error.is_empty() {
    return Err(anyhow!("Incus: {}", response.error));
  }
  serde_json::from_value(response.metadata)
    .context("Incus answered something else than expected")
}

/// Whether `Content-Disposition` carries a non-empty `filename=`.
/// Incus sends `inline;filename=` (empty) for a running container's
/// ring buffer and `inline;filename=/var/log/incus/.../console.log`
/// for a stopped container's file on disk.
fn disposition_has_filename(header: &str) -> bool {
  header.split(';').any(|part| {
    part
      .trim()
      .strip_prefix("filename=")
      .is_some_and(|val| !val.trim().trim_matches('"').is_empty())
  })
}

#[derive(Debug, Clone)]
pub struct ConsoleLog {
  pub bytes: Vec<u8>,
  pub from_file: bool,
  pub truncated: bool,
}

#[derive(Debug)]
pub enum ConsoleLogError {
  /// Incus 500 "connection refused" while an instance's monitor
  /// socket is starting or stopping.
  MonitorRefused(String),
  Other(anyhow::Error),
}

/// Go writes an empty map / list as `null`.
fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
  D: Deserializer<'de>,
  T: Default + Deserialize<'de>,
{
  Option::<T>::deserialize(deserializer)
    .map(Option::unwrap_or_default)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusServer {
  #[serde(default, deserialize_with = "null_default")]
  pub api_extensions: Vec<String>,
  #[serde(default, deserialize_with = "null_default")]
  pub config: HashMap<String, serde_json::Value>,
  pub environment: IncusEnvironment,
}

impl IncusServer {
  /// Whether the server has the Incus 7.5 extension incus-compose
  /// requires before enabling OVN networks (`shared.Incus75Extension`).
  pub fn has_incus_75(&self) -> bool {
    self
      .api_extensions
      .iter()
      .any(|ext| ext == "gpu_physical_clique")
  }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusEnvironment {
  pub server_version: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusProject {
  pub name: String,
  #[serde(default, deserialize_with = "null_default")]
  pub config: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusInstance {
  pub name: String,
  // Required: without them a container would be left out, or shown
  // in a wrong state.
  pub project: String,
  pub status: String,
  pub status_code: u32,
  #[serde(default)]
  pub created_at: String,
  #[serde(default)]
  pub last_used_at: String,
  #[serde(default, deserialize_with = "null_default")]
  pub config: HashMap<String, String>,
  #[serde(default, deserialize_with = "null_default")]
  pub expanded_devices: HashMap<String, HashMap<String, String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusImage {
  pub fingerprint: String,
  pub project: String,
  pub size: i64,
  #[serde(default)]
  pub created_at: String,
  #[serde(default, deserialize_with = "null_default")]
  pub aliases: Vec<IncusImageAlias>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusImageAlias {
  pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusNetwork {
  pub name: String,
  #[serde(default)]
  pub managed: bool,
  #[serde(default)]
  pub description: String,
  #[serde(default, rename = "type")]
  pub network_type: String,
  #[serde(default)]
  pub status: String,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn answers_are_unwrapped() {
    let project = parse_response::<IncusProject>(
      br#"{"type":"sync","status":"Success","status_code":200,"error_code":0,"error":"","metadata":{"name":"app","config":null}}"#,
    )
    .unwrap();
    assert_eq!(project.name, "app");
    assert!(project.config.is_empty());
    let e = parse_response::<IncusProject>(
      br#"{"type":"error","error_code":403,"error":"not authorized","metadata":null}"#,
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("not authorized"));
    parse_response::<IncusProject>(b"<html>").unwrap_err();
  }

  #[tokio::test]
  async fn a_missing_socket_is_an_error() {
    let client =
      IncusClient::for_socket(Path::new("/nonexistent/incus.socket"))
        .unwrap();
    let e = client.server().await.unwrap_err();
    assert!(format!("{e:#}").contains("Failed to reach Incus"));
  }

  #[test]
  fn content_disposition_distinguishes_stopped_console_file() {
    assert!(!disposition_has_filename("inline;filename="));
    assert!(!disposition_has_filename("inline; filename=\"\""));
    assert!(disposition_has_filename(
      "inline;filename=/var/log/incus/app_web-1/console.log"
    ));
  }
}
