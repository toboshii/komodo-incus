//! The parts of the Incus REST API Periphery uses, over the unix
//! socket of the daemon.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, anyhow};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};

use crate::config::periphery_config;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub struct IncusClient(reqwest::Client);

impl IncusClient {
  /// For the socket in the config. Doesn't connect yet.
  pub fn new() -> anyhow::Result<IncusClient> {
    Self::for_socket(&periphery_config().incus_socket)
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

  /// Sets one config key of a project, leaving the others.
  pub async fn set_project_config(
    &self,
    name: &str,
    key: &str,
    value: &str,
  ) -> anyhow::Result<()> {
    let project = self
      .project(name)
      .await?
      .with_context(|| format!("No Incus project {name}"))?;
    let mut config = project.config;
    config.insert(key.to_string(), value.to_string());
    self
      .request::<serde_json::Value>(
        Method::PATCH,
        &format!("/1.0/projects/{}", urlencoding::encode(name)),
        Some(serde_json::json!({
          "description": project.description,
          "config": config,
        })),
      )
      .await?;
    Ok(())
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
      _ => Ok(()),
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
        periphery_config().incus_socket.display()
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
  #[serde(default)]
  pub environment: IncusEnvironment,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusEnvironment {
  #[serde(default)]
  pub server_version: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusProject {
  pub name: String,
  #[serde(default)]
  pub description: String,
  #[serde(default, deserialize_with = "null_default")]
  pub config: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IncusInstance {
  pub name: String,
  #[serde(default)]
  pub project: String,
  #[serde(default)]
  pub status: String,
  #[serde(default)]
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
  #[serde(default)]
  pub project: String,
  #[serde(default)]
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
