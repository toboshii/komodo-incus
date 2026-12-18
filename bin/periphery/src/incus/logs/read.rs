//! Tail, search, and the four log resolvers (never read Incus consoles).

use std::{
  collections::{HashSet, VecDeque},
  fs::File,
  io::{BufRead, BufReader, Read, Seek, SeekFrom},
  path::Path,
};

use anyhow::{Context, anyhow};
use komodo_client::entities::{SearchCombinator, update::Log};
use periphery_client::api::{
  compose::{GetComposeLog, GetComposeLogSearch},
  container::{GetContainerLog, GetContainerLogSearch},
};
use regex::{Regex, RegexBuilder};

use super::{
  OwnedInstance, owned_instances,
  store::{
    LogStorageConfig, instance_log_files, load_state,
    split_stored_line,
  },
};
use crate::incus::{
  client::IncusClient,
  lists::{container_name, is_helper, service_of},
  record::{self, Ownership},
};

const MAX_LOG_LINES: usize = 5000;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_REGEX_BYTES: usize = 1024 * 1024;

pub async fn get_compose_log(
  GetComposeLog {
    project,
    services,
    tail,
    timestamps,
  }: GetComposeLog,
) -> anyhow::Result<Log> {
  let config = LogStorageConfig::from_config();
  let targets =
    resolve_compose_targets(&config.root, &project, &services)
      .await?;
  if targets.is_empty() || tail == 0 {
    return Ok(Log::simple("Get Stack Log", String::new()));
  }
  let tail = tail.min(MAX_LOG_LINES as u64) as usize;
  let stdout = tokio::task::spawn_blocking(move || {
    read_compose_tail(&config, &targets, tail, timestamps)
  })
  .await??;
  Ok(Log::simple("Get Stack Log", stdout))
}

pub async fn search_compose_log(
  GetComposeLogSearch {
    project,
    services,
    terms,
    combinator,
    invert,
    timestamps,
  }: GetComposeLogSearch,
) -> anyhow::Result<Log> {
  let matcher = match LogMatcher::new(&terms, combinator, invert) {
    Ok(m) => m,
    Err(e) => {
      return Ok(Log::error(
        "Search Stack Log",
        format!("Invalid search pattern: {e}"),
      ));
    }
  };
  let config = LogStorageConfig::from_config();
  let targets =
    resolve_compose_targets(&config.root, &project, &services)
      .await?;
  if targets.is_empty() {
    return Ok(Log::simple("Search Stack Log", String::new()));
  }
  let stdout = tokio::task::spawn_blocking(move || {
    read_compose_search(&config, &targets, &matcher, timestamps)
  })
  .await??;
  Ok(Log::simple("Search Stack Log", stdout))
}

pub async fn get_container_log(
  GetContainerLog {
    name,
    tail,
    timestamps,
  }: GetContainerLog,
) -> anyhow::Result<Log> {
  let config = LogStorageConfig::from_config();
  let Some(target) =
    resolve_container_target(&config.root, &name).await?
  else {
    return Ok(Log::error(
      "Get container log",
      format!("No container '{name}' found"),
    ));
  };
  if tail == 0 {
    return Ok(Log::simple("Get container log", String::new()));
  }
  let tail = tail.min(MAX_LOG_LINES as u64) as usize;
  let stdout = tokio::task::spawn_blocking(move || {
    read_container_tail(
      &config,
      &target.incus_project,
      &target.instance_name,
      tail,
      timestamps,
    )
  })
  .await??;
  Ok(Log::simple("Get container log", stdout))
}

pub async fn search_container_log(
  GetContainerLogSearch {
    name,
    terms,
    combinator,
    invert,
    timestamps,
  }: GetContainerLogSearch,
) -> anyhow::Result<Log> {
  let matcher = match LogMatcher::new(&terms, combinator, invert) {
    Ok(m) => m,
    Err(e) => {
      return Ok(Log::error(
        "Get container log grep",
        format!("Invalid search pattern: {e}"),
      ));
    }
  };
  let config = LogStorageConfig::from_config();
  let Some(target) =
    resolve_container_target(&config.root, &name).await?
  else {
    return Ok(Log::error(
      "Get container log grep",
      format!("No container '{name}' found"),
    ));
  };
  let stdout = tokio::task::spawn_blocking(move || {
    read_container_search(
      &config,
      &target.incus_project,
      &target.instance_name,
      &matcher,
      timestamps,
    )
  })
  .await??;
  Ok(Log::simple("Get container log grep", stdout))
}

#[derive(Debug, Clone)]
struct LogTarget {
  incus_project: String,
  instance_name: String,
  label: String,
}

async fn resolve_compose_targets(
  logs_root: &Path,
  project: &str,
  services: &[String],
) -> anyhow::Result<Vec<LogTarget>> {
  let client = IncusClient::new()?;
  let record = match record::ownership(&client, project).await? {
    Ownership::Own(record) => record,
    Ownership::Missing => return Ok(Vec::new()),
  };
  let instances = client.instances(&record.incus_project).await?;
  let mut targets: Vec<LogTarget> = instances
    .iter()
    .filter(|i| !is_helper(i))
    .filter(|i| {
      services.is_empty()
        || service_of(i)
          .is_some_and(|s| services.iter().any(|want| want == s))
    })
    .map(|i| LogTarget {
      incus_project: record.incus_project.clone(),
      instance_name: i.name.clone(),
      label: container_name(&record.project, service_of(i), &i.name),
    })
    .collect();

  if targets.is_empty() {
    let root = logs_root.to_path_buf();
    let state =
      tokio::task::spawn_blocking(move || load_state(&root))
        .await??;
    targets = state
      .instances
      .into_values()
      .filter(|m| m.incus_project == record.incus_project)
      .filter(|m| {
        services.is_empty()
          || m
            .service
            .as_deref()
            .is_some_and(|s| services.iter().any(|want| want == s))
      })
      .map(|m| LogTarget {
        incus_project: m.incus_project,
        instance_name: m.instance_name,
        label: m.container_name,
      })
      .collect();
  }

  targets.sort_by(|a, b| a.label.cmp(&b.label));
  Ok(targets)
}

async fn resolve_container_target(
  logs_root: &Path,
  name: &str,
) -> anyhow::Result<Option<LogTarget>> {
  let records = record::all()?;
  let client = IncusClient::new()?;
  let (projects, instances) =
    tokio::try_join!(client.projects(), client.all_instances())?;
  let owned = owned_instances(&records, &projects, &instances);

  let mut matches: Vec<LogTarget> = owned
    .into_iter()
    .filter_map(|OwnedInstance { record, instance }| {
      let display = container_name(
        &record.project,
        service_of(instance),
        &instance.name,
      );
      let id_match = instance
        .config
        .get("volatile.uuid")
        .is_some_and(|uuid| uuid == name);
      if display == name || id_match {
        Some(LogTarget {
          incus_project: instance.project.clone(),
          instance_name: instance.name.clone(),
          label: display,
        })
      } else {
        None
      }
    })
    .collect();

  if matches.is_empty() {
    let owned_projects: HashSet<String> = records
      .iter()
      .filter(|record| projects.iter().any(|p| record.owns(p)))
      .map(|r| r.incus_project.clone())
      .collect();
    let root = logs_root.to_path_buf();
    let state =
      tokio::task::spawn_blocking(move || load_state(&root))
        .await??;
    matches = state
      .instances
      .into_values()
      .filter(|m| owned_projects.contains(&m.incus_project))
      .filter(|m| m.container_name == name || m.uuid == name)
      .map(|m| LogTarget {
        incus_project: m.incus_project,
        instance_name: m.instance_name,
        label: m.container_name,
      })
      .collect();
  }

  match matches.len() {
    0 => Ok(None),
    1 => Ok(matches.into_iter().next()),
    _ => Err(anyhow!(
      "Multiple Incus containers match '{name}'. Use the container ID instead."
    )),
  }
}

struct LogMatcher {
  regexes: Vec<Regex>,
  combinator: SearchCombinator,
  invert: bool,
}

impl LogMatcher {
  fn new(
    terms: &[String],
    combinator: SearchCombinator,
    invert: bool,
  ) -> anyhow::Result<Self> {
    let mut regexes = Vec::with_capacity(terms.len());
    for term in terms {
      let re = RegexBuilder::new(term)
        .size_limit(MAX_REGEX_BYTES)
        .build()?;
      regexes.push(re);
    }
    Ok(Self {
      regexes,
      combinator,
      invert,
    })
  }

  fn matches(&self, line: &str) -> bool {
    let matched = if self.regexes.is_empty() {
      true
    } else {
      match self.combinator {
        SearchCombinator::Or => {
          self.regexes.iter().any(|re| re.is_match(line))
        }
        SearchCombinator::And => {
          self.regexes.iter().all(|re| re.is_match(line))
        }
      }
    };
    if self.invert { !matched } else { matched }
  }
}

fn tail_stored_lines(
  config: &LogStorageConfig,
  project: &str,
  instance: &str,
  tail: usize,
) -> anyhow::Result<Vec<String>> {
  let files = instance_log_files(
    &config.root,
    project,
    instance,
    config.max_files,
  )?;
  let mut collected: Vec<String> = Vec::new();
  let mut bytes_used = 0usize;

  for path in files.into_iter().rev() {
    let need = tail.saturating_sub(collected.len());
    if need == 0 || bytes_used >= MAX_OUTPUT_BYTES {
      break;
    }
    let chunk = read_tail_lines_from_file(
      &path,
      need,
      MAX_OUTPUT_BYTES.saturating_sub(bytes_used),
    )?;
    for line in chunk.into_iter().rev() {
      bytes_used += line.len() + 1;
      collected.push(line);
      if collected.len() >= tail || bytes_used >= MAX_OUTPUT_BYTES {
        break;
      }
    }
  }

  collected.reverse();
  Ok(collected)
}

fn read_tail_lines_from_file(
  path: &Path,
  max_lines: usize,
  max_bytes: usize,
) -> anyhow::Result<Vec<String>> {
  const CHUNK_SIZE: usize = 8 * 1024;
  let mut file = File::open(path)
    .with_context(|| format!("Failed to open {path:?}"))?;
  let file_len = file.metadata()?.len();
  if file_len == 0 || max_lines == 0 || max_bytes == 0 {
    return Ok(Vec::new());
  }

  let mut pos = file_len;
  let mut carry: Vec<u8> = Vec::new();
  let mut lines: Vec<String> = Vec::new();
  let mut bytes_used = 0usize;
  let mut buf = vec![0u8; CHUNK_SIZE];

  while pos > 0 && lines.len() < max_lines && bytes_used < max_bytes {
    let read_len = (pos as usize).min(CHUNK_SIZE);
    pos -= read_len as u64;
    file.seek(SeekFrom::Start(pos))?;
    file.read_exact(&mut buf[..read_len])?;

    let mut end = read_len;
    for i in (0..read_len).rev() {
      if buf[i] == b'\n' {
        let mut line_bytes = buf[i + 1..end].to_vec();
        line_bytes.extend_from_slice(&carry);
        carry.clear();
        end = i;
        if pos + i as u64 + 1 == file_len && line_bytes.is_empty() {
          continue;
        }
        let line = String::from_utf8_lossy(&line_bytes).into_owned();
        bytes_used += line.len() + 1;
        lines.push(line);
        if lines.len() >= max_lines || bytes_used >= max_bytes {
          break;
        }
      }
    }
    if lines.len() < max_lines && bytes_used < max_bytes && end > 0 {
      let mut new_carry = buf[..end].to_vec();
      new_carry.extend_from_slice(&carry);
      carry = new_carry;
    }
  }

  if !carry.is_empty()
    && lines.len() < max_lines
    && bytes_used < max_bytes
  {
    lines.push(String::from_utf8_lossy(&carry).into_owned());
  }

  lines.reverse();
  Ok(lines)
}

fn read_container_tail(
  config: &LogStorageConfig,
  project: &str,
  instance: &str,
  tail: usize,
  timestamps: bool,
) -> anyhow::Result<String> {
  let stored = tail_stored_lines(config, project, instance, tail)?;
  let mut out = String::new();
  for raw in &stored {
    out.push_str(format_container_line(raw, timestamps));
    out.push('\n');
  }
  Ok(out)
}

fn read_compose_tail(
  config: &LogStorageConfig,
  targets: &[LogTarget],
  tail: usize,
  timestamps: bool,
) -> anyhow::Result<String> {
  let width =
    targets.iter().map(|t| t.label.len()).max().unwrap_or(0);
  let mut merged: Vec<MergedLine> = Vec::new();
  for (target_idx, target) in targets.iter().enumerate() {
    let stored = tail_stored_lines(
      config,
      &target.incus_project,
      &target.instance_name,
      tail,
    )?;
    for (line_idx, raw) in stored.into_iter().enumerate() {
      let (ts, text) = split_stored_line(&raw);
      let formatted = format_compose_line(
        &target.label,
        width,
        ts,
        text,
        timestamps,
      );
      merged.push(MergedLine {
        timestamp: ts.to_string(),
        target_idx,
        line_idx,
        formatted,
      });
    }
  }
  Ok(finish_merged(merged))
}

fn read_container_search(
  config: &LogStorageConfig,
  project: &str,
  instance: &str,
  matcher: &LogMatcher,
  timestamps: bool,
) -> anyhow::Result<String> {
  let files = instance_log_files(
    &config.root,
    project,
    instance,
    config.max_files,
  )?;
  let mut ring: VecDeque<String> = VecDeque::new();
  let mut bytes_used = 0usize;
  let mut buf = Vec::new();

  for path in files {
    let mut reader = BufReader::new(
      File::open(&path)
        .with_context(|| format!("Failed to open {path:?}"))?,
    );
    loop {
      buf.clear();
      let n = reader.read_until(b'\n', &mut buf)?;
      if n == 0 {
        break;
      }
      if buf.last() == Some(&b'\n') {
        buf.pop();
      }
      let raw = String::from_utf8_lossy(&buf);
      let formatted = format_container_line(&raw, timestamps);
      if matcher.matches(formatted) {
        push_bounded(
          &mut ring,
          &mut bytes_used,
          formatted.to_string(),
          MAX_LOG_LINES,
          MAX_OUTPUT_BYTES,
        );
      }
    }
  }

  let mut out = String::with_capacity(bytes_used);
  for line in ring {
    out.push_str(&line);
    out.push('\n');
  }
  Ok(out)
}

fn read_compose_search(
  config: &LogStorageConfig,
  targets: &[LogTarget],
  matcher: &LogMatcher,
  timestamps: bool,
) -> anyhow::Result<String> {
  let width =
    targets.iter().map(|t| t.label.len()).max().unwrap_or(0);
  let mut merged: Vec<MergedLine> = Vec::new();
  let per_target_byte_cap =
    (MAX_OUTPUT_BYTES / targets.len().max(1)).max(64 * 1024);

  for (target_idx, target) in targets.iter().enumerate() {
    let files = instance_log_files(
      &config.root,
      &target.incus_project,
      &target.instance_name,
      config.max_files,
    )?;
    let mut ring: VecDeque<(String, usize, String)> = VecDeque::new();
    let mut bytes_used = 0usize;
    let mut buf = Vec::new();
    let mut line_idx = 0usize;

    for path in files {
      let mut reader = BufReader::new(
        File::open(&path)
          .with_context(|| format!("Failed to open {path:?}"))?,
      );
      loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
          break;
        }
        if buf.last() == Some(&b'\n') {
          buf.pop();
        }
        let raw = String::from_utf8_lossy(&buf);
        let (ts, text) = split_stored_line(&raw);
        let formatted = format_compose_line(
          &target.label,
          width,
          ts,
          text,
          timestamps,
        );
        if matcher.matches(&formatted) {
          let item_bytes = formatted.len() + ts.len() + 1;
          while ring.len() >= MAX_LOG_LINES
            || (bytes_used + item_bytes > per_target_byte_cap
              && !ring.is_empty())
          {
            if let Some((old_ts, _, old_fmt)) = ring.pop_front() {
              bytes_used = bytes_used
                .saturating_sub(old_fmt.len() + old_ts.len() + 1);
            }
          }
          bytes_used += item_bytes;
          ring.push_back((ts.to_string(), line_idx, formatted));
        }
        line_idx += 1;
      }
    }

    for (timestamp, line_idx, formatted) in ring {
      merged.push(MergedLine {
        timestamp,
        target_idx,
        line_idx,
        formatted,
      });
    }
  }

  Ok(finish_merged(merged))
}

struct MergedLine {
  timestamp: String,
  target_idx: usize,
  line_idx: usize,
  formatted: String,
}

fn finish_merged(mut merged: Vec<MergedLine>) -> String {
  merged.sort_by(|a, b| {
    a.timestamp
      .cmp(&b.timestamp)
      .then_with(|| a.target_idx.cmp(&b.target_idx))
      .then_with(|| a.line_idx.cmp(&b.line_idx))
  });
  let mut total_bytes = 0usize;
  let mut start = merged.len();
  for i in (0..merged.len()).rev() {
    let line_len = merged[i].formatted.len() + 1;
    if total_bytes + line_len > MAX_OUTPUT_BYTES
      && start < merged.len()
    {
      break;
    }
    total_bytes += line_len;
    start = i;
  }
  let mut out = String::with_capacity(total_bytes);
  for line in &merged[start..] {
    out.push_str(&line.formatted);
    out.push('\n');
  }
  out
}

fn push_bounded(
  ring: &mut VecDeque<String>,
  bytes_used: &mut usize,
  line: String,
  max_lines: usize,
  max_bytes: usize,
) {
  let len = line.len() + 1;
  while ring.len() >= max_lines
    || (*bytes_used + len > max_bytes && !ring.is_empty())
  {
    if let Some(old) = ring.pop_front() {
      *bytes_used = bytes_used.saturating_sub(old.len() + 1);
    }
  }
  *bytes_used += len;
  ring.push_back(line);
}

fn format_container_line(raw: &str, timestamps: bool) -> &str {
  if timestamps {
    raw
  } else {
    split_stored_line(raw).1
  }
}

fn format_compose_line(
  label: &str,
  width: usize,
  ts: &str,
  text: &str,
  timestamps: bool,
) -> String {
  if timestamps && !ts.is_empty() {
    format!("{label:<width$}  | {ts} {text}")
  } else {
    format!("{label:<width$}  | {text}")
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use serde_json::json;

  use super::*;
  use crate::{
    incus::{
      fake::FakeIncus,
      logs::{
        Collector,
        store::{STATE_FILE, append_lines},
      },
      record::ComposeFiles,
    },
    test_dir::test_dir,
  };

  /// Deploys `project` as Komodo does: writes its record and creates
  /// the marked Incus project in `fake`.
  async fn make_owned(fake: &FakeIncus, project: &str) {
    let client = IncusClient::new().unwrap();
    let rec = record::begin_deploy(
      &client,
      project,
      ComposeFiles {
        directory: String::from("/app"),
        files: vec![String::from("/app/compose.yaml")],
        env_files: Vec::new(),
      },
      Some(String::from("1.5.0")),
    )
    .await
    .unwrap();
    assert!(fake.path("projects").join(&rec.incus_project).exists());
  }

  #[tokio::test]
  async fn resolvers_cover_own_missing_foreign_one_service_tail_zero_and_bad_regex()
   {
    let fake = FakeIncus::start("logs-resolvers");
    make_owned(&fake, "app").await;
    fake.project("foreign", None);
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u-web" }),
    );
    fake.instance(
      "app",
      "api-1",
      json!({ "user.label.incus-compose.service": "api", "volatile.uuid": "u-api" }),
    );
    // Helper instance in owned project must be excluded.
    fake.instance(
      "app",
      "temp-1",
      json!({ "user.incus-compose.temp": "true", "volatile.uuid": "u-temp" }),
    );
    fake.write_console("app", "web-1", b"web-hello\r\nweb-err\r\n");
    fake.write_console("app", "api-1", b"api-ok\r\n");
    fake.write_console("app", "temp-1", b"temp-noise\r\n");

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.poll_once().await;

    // Own compose log (all services + one service + tail 0).
    let all = get_compose_log(GetComposeLog {
      project: "app".into(),
      services: vec![],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert!(all.success);
    assert!(all.stdout.contains("app-web-1  | web-hello"));
    assert!(all.stdout.contains("app-api-1  | api-ok"));
    assert!(!all.stdout.contains("temp-noise"));

    // Compose search: service filter, And, invert, timestamps, missing, foreign.
    let sc = search_compose_log(GetComposeLogSearch {
      project: "app".into(),
      services: vec!["web".into()],
      terms: vec!["web".into(), "err".into()],
      combinator: SearchCombinator::And,
      invert: false,
      timestamps: true,
    })
    .await
    .unwrap();
    assert!(sc.success && sc.stdout.lines().count() == 1);
    assert!(
      sc.stdout.contains("app-web-1  | ")
        && sc.stdout.contains("Z web-err")
    );

    let sc_missing = search_compose_log(GetComposeLogSearch {
      project: "nope".into(),
      services: vec![],
      terms: vec!["x".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(sc_missing.stdout, "");

    search_compose_log(GetComposeLogSearch {
      project: "foreign".into(),
      services: vec![],
      terms: vec!["x".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap_err();

    let one = get_compose_log(GetComposeLog {
      project: "app".into(),
      services: vec!["api".into()],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(one.stdout, "app-api-1  | api-ok\n");

    let zero = get_compose_log(GetComposeLog {
      project: "app".into(),
      services: vec![],
      tail: 0,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(zero.stdout, "");

    // Own container log + tail 0 + search + invalid pattern.
    let cl = get_container_log(GetContainerLog {
      name: "app-web-1".into(),
      tail: 1,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cl.stdout, "web-err\n");

    let cl0 = get_container_log(GetContainerLog {
      name: "app-web-1".into(),
      tail: 0,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cl0.stdout, "");

    let cs = search_container_log(GetContainerLogSearch {
      name: "app-web-1".into(),
      terms: vec!["err".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cs.stdout, "web-err\n");

    // Empty terms match everything (and invert matches nothing).
    let cs_empty = search_container_log(GetContainerLogSearch {
      name: "app-web-1".into(),
      terms: vec![],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cs_empty.stdout, "web-hello\nweb-err\n");
    let cs_empty_inv = search_container_log(GetContainerLogSearch {
      name: "app-web-1".into(),
      terms: vec![],
      combinator: SearchCombinator::Or,
      invert: true,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cs_empty_inv.stdout, "");

    // Missing container search returns Log::error.
    let cs_miss = search_container_log(GetContainerLogSearch {
      name: "nope-web-1".into(),
      terms: vec!["x".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert!(!cs_miss.success);

    let bad_re = search_compose_log(GetComposeLogSearch {
      project: "app".into(),
      services: vec![],
      terms: vec!["[unclosed".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert!(!bad_re.success);
    assert!(bad_re.stderr.contains("Invalid search pattern"));

    let bad_re_c = search_container_log(GetContainerLogSearch {
      name: "app-web-1".into(),
      terms: vec!["[unclosed".into()],
      combinator: SearchCombinator::Or,
      invert: false,
      timestamps: false,
    })
    .await
    .unwrap();
    assert!(!bad_re_c.success);

    // Missing project returns empty; missing container returns Log::error.
    let missing_p = get_compose_log(GetComposeLog {
      project: "nope".into(),
      services: vec![],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(missing_p.stdout, "");

    let missing_c = get_container_log(GetContainerLog {
      name: "nope-web-1".into(),
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert!(!missing_c.success);
    assert!(missing_c.stderr.contains("No container"));

    // Foreign project is refused with an error.
    let e = get_compose_log(GetComposeLog {
      project: "foreign".into(),
      services: vec![],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap_err();
    assert!(e.to_string().contains("not created by Komodo"), "{e}");
  }

  #[tokio::test]
  async fn resolvers_serve_destroyed_stack_from_state_and_fail_on_corrupt_state()
   {
    let fake = FakeIncus::start("logs-destroyed-state");
    make_owned(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u-web" }),
    );
    fake.instance(
      "app",
      "api-1",
      json!({ "user.label.incus-compose.service": "api", "volatile.uuid": "u-api" }),
    );
    fake.write_console("app", "web-1", b"before-destroy\r\n");
    fake.write_console("app", "api-1", b"api-before-destroy\r\n");

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.poll_once().await;

    // Destroy containers (project and record stay, as `down` does).
    fake.remove_instance("app", "web-1");
    fake.remove_instance("app", "api-1");

    let stack_log = get_compose_log(GetComposeLog {
      project: "app".into(),
      services: vec!["web".into()],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(stack_log.stdout, "app-web-1  | before-destroy\n");

    let cont_log = get_container_log(GetContainerLog {
      name: "u-web".into(),
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(cont_log.stdout, "before-destroy\n");

    // Corrupt state.json -> resolvers must return Err, not empty logs.
    std::fs::write(
      fake.path("root/incus/logs").join(STATE_FILE),
      "{bad",
    )
    .unwrap();
    get_compose_log(GetComposeLog {
      project: "app".into(),
      services: vec![],
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap_err();
    get_container_log(GetContainerLog {
      name: "app-web-1".into(),
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap_err();
  }

  #[tokio::test]
  async fn container_resolver_refuses_duplicate_name_and_accepts_id()
  {
    let fake = FakeIncus::start("logs-dup-name");
    make_owned(&fake, "p1").await;
    make_owned(&fake, "p2").await;
    // Both projects use custom container_name "shared".
    fake.instance(
      "p1",
      "shared",
      json!({ "user.label.incus-compose.service": "db", "volatile.uuid": "uuid-p1" }),
    );
    fake.instance(
      "p2",
      "shared",
      json!({ "user.label.incus-compose.service": "db", "volatile.uuid": "uuid-p2" }),
    );
    fake.write_console("p1", "shared", b"from-p1\r\n");
    fake.write_console("p2", "shared", b"from-p2\r\n");

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.poll_once().await;

    let e = get_container_log(GetContainerLog {
      name: "shared".into(),
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap_err();
    assert!(
      e.to_string().contains("Multiple Incus containers"),
      "{e}"
    );

    let by_id = get_container_log(GetContainerLog {
      name: "uuid-p2".into(),
      tail: 50,
      timestamps: false,
    })
    .await
    .unwrap();
    assert_eq!(by_id.stdout, "from-p2\n");
  }

  fn test_config(name: &str) -> LogStorageConfig {
    LogStorageConfig {
      root: test_dir(name).join("logs"),
      max_file_bytes: 1024 * 1024,
      max_files: 3,
      retention: Duration::from_secs(60),
    }
  }

  fn reference_tail(
    content: &str,
    max_lines: usize,
    max_bytes: usize,
  ) -> Vec<String> {
    if content.is_empty() || max_lines == 0 || max_bytes == 0 {
      return Vec::new();
    }
    let all: Vec<&str> = content.lines().collect();
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for &line in all.iter().rev() {
      if out.len() >= max_lines || bytes >= max_bytes {
        break;
      }
      bytes += line.len() + 1;
      out.push(line.to_string());
    }
    out.reverse();
    out
  }

  #[test]
  fn read_tail_matches_whole_file_across_chunk_borders_and_byte_bound()
   {
    let dir = test_dir("incus-tail-border");
    // Lines landing on 8191, 8192, 8193 bytes, empty lines, and no trailing newline.
    let cases = [
      "a\nb\nc\n".to_string(),
      "a\nb\nc".to_string(),
      format!(
        "{}\n{}\n{}\n",
        "x".repeat(8191),
        "y".repeat(8192),
        "z".repeat(8193)
      ),
      format!(
        "{}\n\n{}\nshort\n",
        "m".repeat(8190),
        "n".repeat(8195)
      ),
      (0..400)
        .map(|i| format!("line-{i:04}-{}", "p".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n",
    ];
    for (idx, content) in cases.iter().enumerate() {
      let path = dir.join(format!("case-{idx}.log"));
      std::fs::write(&path, content).unwrap();
      for max_lines in [0, 1, 2, 5, 50, 500] {
        for max_bytes in [0, 10, 100, 8192, 100_000] {
          let got =
            read_tail_lines_from_file(&path, max_lines, max_bytes)
              .unwrap();
          let want = reference_tail(content, max_lines, max_bytes);
          assert_eq!(
            got, want,
            "case={idx} max_lines={max_lines} max_bytes={max_bytes}"
          );
        }
      }
    }
  }

  #[test]
  fn tail_timestamps_and_compose_merge() {
    let cfg = test_config("incus-logs-merge");
    append_lines(
      &cfg,
      "app",
      "web-1",
      "2026-12-17T00:00:01.000000000Z",
      &["web-first".into()],
    )
    .unwrap();
    append_lines(
      &cfg,
      "app",
      "api-1",
      "2026-12-17T00:00:02.000000000Z",
      &["api-second".into()],
    )
    .unwrap();
    append_lines(
      &cfg,
      "app",
      "web-1",
      "2026-12-17T00:00:03.000000000Z",
      &["web-third".into()],
    )
    .unwrap();

    assert_eq!(
      read_container_tail(&cfg, "app", "web-1", 1, false).unwrap(),
      "web-third\n"
    );
    assert_eq!(
      read_container_tail(&cfg, "app", "web-1", 1, true).unwrap(),
      "2026-12-17T00:00:03.000000000Z web-third\n"
    );

    let targets = vec![
      LogTarget {
        incus_project: "app".into(),
        instance_name: "api-1".into(),
        label: "app-api-1".into(),
      },
      LogTarget {
        incus_project: "app".into(),
        instance_name: "web-1".into(),
        label: "app-worker-1".into(),
      },
    ];
    assert_eq!(
      read_compose_tail(&cfg, &targets, 10, false).unwrap(),
      "app-worker-1  | web-first\napp-api-1     | api-second\napp-worker-1  | web-third\n"
    );
    assert_eq!(
      read_compose_tail(&cfg, &targets, 10, true).unwrap(),
      "app-worker-1  | 2026-12-17T00:00:01.000000000Z web-first\n\
       app-api-1     | 2026-12-17T00:00:02.000000000Z api-second\n\
       app-worker-1  | 2026-12-17T00:00:03.000000000Z web-third\n"
    );

    // Tail and search span rotated files (.log.2 -> .log.1 -> .log) in order.
    let rot_cfg = LogStorageConfig {
      root: test_dir("incus-logs-rot-read").join("logs"),
      max_file_bytes: 50,
      max_files: 3,
      retention: Duration::from_secs(60),
    };
    for n in 1..=3 {
      let ts = format!("2026-12-17T00:00:0{n}.000000000Z");
      append_lines(
        &rot_cfg,
        "app",
        "web-1",
        &ts,
        &[format!("rot-batch-{n}-padding-padding")],
      )
      .unwrap();
    }
    assert_eq!(
      read_container_tail(&rot_cfg, "app", "web-1", 10, false)
        .unwrap(),
      "rot-batch-1-padding-padding\nrot-batch-2-padding-padding\nrot-batch-3-padding-padding\n"
    );
    let m = LogMatcher::new(
      &["batch-[13]".into()],
      SearchCombinator::Or,
      false,
    )
    .unwrap();
    assert_eq!(
      read_container_search(&rot_cfg, "app", "web-1", &m, false)
        .unwrap(),
      "rot-batch-1-padding-padding\nrot-batch-3-padding-padding\n"
    );
  }

  #[test]
  fn search_supports_or_and_invert_and_core_dash_escape() {
    let cfg = test_config("incus-logs-search");
    append_lines(
      &cfg,
      "app",
      "web-1",
      "2026-12-17T00:00:01.000000000Z",
      &[
        "info startup ok".into(),
        "warn disk high".into(),
        "error disk full".into(),
        "flag -v enabled".into(),
      ],
    )
    .unwrap();

    let m = LogMatcher::new(
      &["warn".into(), "error".into()],
      SearchCombinator::Or,
      false,
    )
    .unwrap();
    assert_eq!(
      read_container_search(&cfg, "app", "web-1", &m, false).unwrap(),
      "warn disk high\nerror disk full\n"
    );

    let m = LogMatcher::new(
      &["warn".into(), "error".into()],
      SearchCombinator::Or,
      true,
    )
    .unwrap();
    assert_eq!(
      read_container_search(&cfg, "app", "web-1", &m, false).unwrap(),
      "info startup ok\nflag -v enabled\n"
    );

    let m = LogMatcher::new(
      &["disk".into(), "error".into()],
      SearchCombinator::And,
      false,
    )
    .unwrap();
    assert_eq!(
      read_container_search(&cfg, "app", "web-1", &m, false).unwrap(),
      "error disk full\n"
    );

    let m = LogMatcher::new(
      &["disk".into(), "error".into()],
      SearchCombinator::And,
      true,
    )
    .unwrap();
    assert_eq!(
      read_container_search(&cfg, "app", "web-1", &m, false).unwrap(),
      "info startup ok\nwarn disk high\nflag -v enabled\n"
    );

    let m =
      LogMatcher::new(&["[-]v".into()], SearchCombinator::Or, false)
        .unwrap();
    assert_eq!(
      read_container_search(&cfg, "app", "web-1", &m, false).unwrap(),
      "flag -v enabled\n"
    );
  }
}
