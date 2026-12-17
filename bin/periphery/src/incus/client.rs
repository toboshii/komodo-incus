//! The parts of the Incus REST API Periphery uses, over the unix
//! socket of the daemon.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, anyhow};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};

use super::config;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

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

  /// Creates a project with one config key set (the deploy record
  /// mark). Fails if the project already exists or Incus returns 404.
  pub async fn create_project(
    &self,
    name: &str,
    key: &str,
    value: &str,
  ) -> anyhow::Result<()> {
    self
      .request::<serde_json::Value>(
        Method::POST,
        "/1.0/projects",
        Some(serde_json::json!({
          "name": name,
          "config": {
            key: value,
          },
        })),
      )
      .await?
      .with_context(|| {
        format!("Incus has no /1.0/projects ({name})")
      })?;
    Ok(())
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
  pub config: HashMap<String, serde_json::Value>,
  pub environment: IncusEnvironment,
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
  pub project: String,
  #[serde(default, deserialize_with = "null_default")]
  pub config: HashMap<String, String>,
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
}
