//! On-disk log files, rotation, private permissions, and collector state.

use std::{
  collections::{HashMap, HashSet},
  fs::{DirBuilder, OpenOptions},
  io::{ErrorKind, Write},
  os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
  path::{Path, PathBuf},
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};

use super::super::config;

pub(super) const TIMESTAMP_LEN: usize = 30;
pub(super) const STATE_FILE: &str = "state.json";
pub(super) const BAD_STATE_FILE: &str = "state.json.bad";
const RUNNING_TAIL_LEN: usize = 64;

#[derive(Debug, Clone)]
pub(super) struct LogStorageConfig {
  pub(super) root: PathBuf,
  pub(super) max_file_bytes: u64,
  pub(super) max_files: usize,
  pub(super) retention: Duration,
}

impl LogStorageConfig {
  pub(super) fn from_config() -> Self {
    let cfg = config();
    Self {
      root: cfg.root_directory.join("incus").join("logs"),
      max_file_bytes: cfg
        .incus_log_max_size_mb
        .max(1)
        .saturating_mul(1024 * 1024),
      max_files: cfg.incus_log_max_files.max(1),
      retention: Duration::from_secs(
        cfg.incus_log_retention_days.saturating_mul(86_400),
      ),
    }
  }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct PersistedState {
  /// Key: `{incus_project}/{instance_name}`.
  #[serde(default)]
  pub(super) instances: HashMap<String, InstanceMeta>,
}

#[derive(
  Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub(super) struct InstanceMeta {
  #[serde(default)]
  pub(super) compose_project: String,
  #[serde(default)]
  pub(super) incus_project: String,
  #[serde(default)]
  pub(super) instance_name: String,
  #[serde(default)]
  pub(super) service: Option<String>,
  #[serde(default)]
  pub(super) container_name: String,
  #[serde(default)]
  pub(super) uuid: String,
  #[serde(default)]
  pub(super) stopped_read: Option<StoppedRead>,
  #[serde(default)]
  pub(super) running_cursor: Option<RunningCursor>,
  /// Unterminated line bytes buffered in `LineSplitter`, hex-encoded
  /// so partial lines survive Periphery restarts.
  #[serde(default)]
  pub(super) partial_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoppedRead {
  pub(super) uuid: String,
  pub(super) last_used_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RunningCursor {
  pub(super) uuid: String,
  pub(super) last_used_at: String,
  pub(super) bytes_read: usize,
  pub(super) tail_hex: String,
}

impl RunningCursor {
  pub(super) fn advance(&mut self, chunk: &[u8]) {
    if chunk.is_empty() {
      return;
    }
    self.bytes_read = self.bytes_read.saturating_add(chunk.len());
    let mut tail = hex::decode(&self.tail_hex).unwrap_or_default();
    if chunk.len() >= RUNNING_TAIL_LEN {
      tail.clear();
      tail
        .extend_from_slice(&chunk[chunk.len() - RUNNING_TAIL_LEN..]);
    } else {
      tail.extend_from_slice(chunk);
      if tail.len() > RUNNING_TAIL_LEN {
        let drop_n = tail.len() - RUNNING_TAIL_LEN;
        tail.drain(..drop_n);
      }
    }
    self.tail_hex = hex::encode(&tail);
  }
}

pub(super) fn instance_key(project: &str, instance: &str) -> String {
  format!("{project}/{instance}")
}

/// Fixed-width UTC RFC3339 nanosecond timestamp (30 ASCII bytes).
pub(super) fn format_timestamp(time: SystemTime) -> String {
  let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
  let total_secs = dur.as_secs() as i64;
  let nanos = dur.subsec_nanos();
  let days = total_secs.div_euclid(86_400);
  let secs_of_day = total_secs.rem_euclid(86_400);
  let hour = secs_of_day / 3600;
  let minute = (secs_of_day % 3600) / 60;
  let second = secs_of_day % 60;
  let (year, month, day) = civil_from_days(days);
  format!(
    "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z"
  )
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
  let z = days + 719_468;
  let era = z.div_euclid(146_097);
  let doe = z - era * 146_097;
  let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
  let y = yoe + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let d = doy - (153 * mp + 2) / 5 + 1;
  let m = if mp < 10 { mp + 3 } else { mp - 9 };
  let year = if m <= 2 { y + 1 } else { y };
  (year, m, d)
}

pub(super) fn split_stored_line(line: &str) -> (&str, &str) {
  let b = line.as_bytes();
  if b.len() > TIMESTAMP_LEN
    && b[TIMESTAMP_LEN] == b' '
    && b[4] == b'-'
    && b[7] == b'-'
    && b[10] == b'T'
    && b[13] == b':'
    && b[16] == b':'
    && b[19] == b'.'
    && b[29] == b'Z'
  {
    (&line[..TIMESTAMP_LEN], &line[TIMESTAMP_LEN + 1..])
  } else {
    ("", line)
  }
}

pub(super) fn validate_path_component(
  name: &str,
) -> anyhow::Result<()> {
  if name.is_empty()
    || name.starts_with('.')
    || name.contains("..")
    || !name.bytes().all(|b| {
      b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
    })
  {
    return Err(anyhow!("Invalid log path component {name:?}"));
  }
  Ok(())
}

pub(super) fn ensure_private_dir(path: &Path) -> anyhow::Result<()> {
  if !path.exists() {
    DirBuilder::new()
      .recursive(true)
      .mode(0o700)
      .create(path)
      .with_context(|| format!("Failed to create {path:?}"))?;
  }
  std::fs::set_permissions(
    path,
    std::fs::Permissions::from_mode(0o700),
  )
  .with_context(|| format!("Failed to set permissions on {path:?}"))
}

pub(super) fn instance_log_path(
  root: &Path,
  project: &str,
  instance: &str,
) -> anyhow::Result<PathBuf> {
  validate_path_component(project)?;
  validate_path_component(instance)?;
  Ok(root.join(project).join(format!("{instance}.log")))
}

pub(super) fn rotated_log_path(
  active: &Path,
  index: usize,
) -> PathBuf {
  let mut os = active.as_os_str().to_os_string();
  os.push(format!(".{index}"));
  PathBuf::from(os)
}

/// Existing log files for an instance from oldest to newest.
pub(super) fn instance_log_files(
  root: &Path,
  project: &str,
  instance: &str,
  max_files: usize,
) -> anyhow::Result<Vec<PathBuf>> {
  let active = instance_log_path(root, project, instance)?;
  let mut files = Vec::new();
  for i in (1..max_files).rev() {
    let p = rotated_log_path(&active, i);
    if p.is_file() {
      files.push(p);
    }
  }
  if active.is_file() {
    files.push(active);
  }
  Ok(files)
}

/// Appends one batch, or nothing when it fails: the caller tries it
/// again, which would store the lines twice. So a full file is rotated
/// before the write, not after it.
pub(super) fn append_lines(
  config: &LogStorageConfig,
  project: &str,
  instance: &str,
  timestamp: &str,
  lines: &[String],
) -> anyhow::Result<()> {
  if lines.is_empty() {
    return Ok(());
  }
  validate_path_component(project)?;
  validate_path_component(instance)?;
  ensure_private_dir(&config.root)?;
  let project_dir = config.root.join(project);
  ensure_private_dir(&project_dir)?;
  let active = project_dir.join(format!("{instance}.log"));

  let mut buf = Vec::new();
  for line in lines {
    writeln!(buf, "{timestamp} {line}")?;
  }

  let full = active
    .metadata()
    .is_ok_and(|file| file.len() >= config.max_file_bytes);
  if full {
    rotate_log(&active, config.max_files)?;
  }

  let mut file = OpenOptions::new()
    .create(true)
    .append(true)
    .mode(0o600)
    .open(&active)
    .with_context(|| format!("Failed to open {active:?}"))?;

  let initial_len = file
    .metadata()
    .with_context(|| format!("Failed to stat {active:?}"))?
    .len();

  if let Err(e) = file.write_all(&buf).and_then(|()| file.flush()) {
    let _ = file.set_len(initial_len);
    return Err(e)
      .with_context(|| format!("Failed to write {active:?}"));
  }

  Ok(())
}

fn rotate_log(active: &Path, max_files: usize) -> anyhow::Result<()> {
  if max_files <= 1 {
    OpenOptions::new()
      .write(true)
      .truncate(true)
      .mode(0o600)
      .open(active)
      .with_context(|| format!("Failed to truncate {active:?}"))?;
    return Ok(());
  }
  let oldest = rotated_log_path(active, max_files - 1);
  if oldest.exists() {
    std::fs::remove_file(&oldest)
      .with_context(|| format!("Failed to remove {oldest:?}"))?;
  }
  for i in (1..max_files - 1).rev() {
    let from = rotated_log_path(active, i);
    if from.exists() {
      let to = rotated_log_path(active, i + 1);
      std::fs::rename(&from, &to).with_context(|| {
        format!("Failed to rotate {from:?} to {to:?}")
      })?;
    }
  }
  let first_backup = rotated_log_path(active, 1);
  if active.exists() {
    std::fs::rename(active, &first_backup).with_context(|| {
      format!("Failed to rotate {active:?} to {first_backup:?}")
    })?;
  }
  Ok(())
}

/// Missing state file is normal on first run; any other read or parse
/// error is returned to the caller.
pub(super) fn load_state(
  root: &Path,
) -> anyhow::Result<PersistedState> {
  let path = root.join(STATE_FILE);
  let bytes = match std::fs::read(&path) {
    Ok(bytes) => bytes,
    Err(e) if e.kind() == ErrorKind::NotFound => {
      return Ok(PersistedState::default());
    }
    Err(e) => {
      return Err(e)
        .with_context(|| format!("Failed to read {path:?}"));
    }
  };
  serde_json::from_slice(&bytes)
    .with_context(|| format!("Invalid Incus log state {path:?}"))
}

/// Collector startup loader: quarantines a corrupt `state.json` to
/// `state.json.bad`, warns once, and starts fresh.
pub(super) fn load_state_or_quarantine(
  root: &Path,
) -> PersistedState {
  match load_state(root) {
    Ok(state) => state,
    Err(e) => {
      let src = root.join(STATE_FILE);
      let dst = root.join(BAD_STATE_FILE);
      warn!(
        "Incus log collector: unreadable state, keeping as {}: {e:#}",
        dst.display()
      );
      if src.exists()
        && let Err(re) = std::fs::rename(&src, &dst)
      {
        warn!(
          "Incus log collector: failed to move {} to {}: {re}",
          src.display(),
          dst.display()
        );
      }
      PersistedState::default()
    }
  }
}

pub(super) fn save_state(
  root: &Path,
  state: &PersistedState,
) -> anyhow::Result<()> {
  ensure_private_dir(root)?;
  let path = root.join(STATE_FILE);
  let bytes = serde_json::to_vec(state)?;
  mogh_secret_file::write(&path, bytes)
    .with_context(|| format!("Failed to write {path:?}"))
}

/// Removes expired files of vanished instances and rotated files
/// beyond `config.max_files`. Keeps going on removal errors and
/// returns the first one so the collector reports it once.
pub(super) fn cleanup_old_logs(
  config: &LogStorageConfig,
  active_keys: &HashSet<String>,
  active_projects: &HashSet<String>,
  persisted: &mut PersistedState,
) -> anyhow::Result<()> {
  let entries = match std::fs::read_dir(&config.root) {
    Ok(entries) => entries,
    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
    Err(e) => {
      return Err(e).with_context(|| {
        format!("Failed to read {:?}", config.root)
      });
    }
  };

  let mut existing_keys = HashSet::new();
  let mut first_err: Option<anyhow::Error> = None;

  for entry in entries {
    let entry = entry?;
    let project_path = entry.path();
    if !project_path.is_dir() {
      continue;
    }
    let Some(project) =
      entry.file_name().to_str().map(str::to_string)
    else {
      continue;
    };

    let mut remaining_files = 0usize;
    let file_entries = match std::fs::read_dir(&project_path) {
      Ok(entries) => entries,
      Err(e) => {
        if first_err.is_none() {
          first_err = Some(
            anyhow!(e)
              .context(format!("Failed to read {project_path:?}")),
          );
        }
        continue;
      }
    };

    for file_entry in file_entries {
      let file_entry = match file_entry {
        Ok(e) => e,
        Err(e) => {
          if first_err.is_none() {
            first_err = Some(anyhow!(e));
          }
          continue;
        }
      };
      let file_path = file_entry.path();
      if !file_path.is_file() {
        remaining_files += 1;
        continue;
      }
      let Some(file_name) =
        file_entry.file_name().to_str().map(str::to_string)
      else {
        remaining_files += 1;
        continue;
      };
      let Some((instance, rot_idx)) = parse_log_filename(&file_name)
      else {
        remaining_files += 1;
        continue;
      };

      // Excess rotated backups left behind after lowering max_files.
      let excess_rotation =
        rot_idx.is_some_and(|idx| idx >= config.max_files);
      let key = instance_key(&project, instance);
      let expired = !active_keys.contains(&key)
        && file_path
          .metadata()
          .and_then(|m| m.modified())
          .ok()
          .and_then(|mtime| mtime.elapsed().ok())
          .is_some_and(|age| age >= config.retention);

      if excess_rotation || expired {
        if let Err(e) = std::fs::remove_file(&file_path) {
          if first_err.is_none() {
            first_err = Some(
              anyhow!(e)
                .context(format!("Failed to remove {file_path:?}")),
            );
          }
          remaining_files += 1;
          existing_keys.insert(key);
        }
      } else {
        existing_keys.insert(key);
        remaining_files += 1;
      }
    }

    if remaining_files == 0
      && !active_projects.contains(&project)
      && let Err(e) = std::fs::remove_dir(&project_path)
      && first_err.is_none()
    {
      first_err = Some(
        anyhow!(e)
          .context(format!("Failed to remove {project_path:?}")),
      );
    }
  }

  persisted.instances.retain(|key, _| {
    active_keys.contains(key) || existing_keys.contains(key)
  });

  match first_err {
    Some(e) => Err(e),
    None => Ok(()),
  }
}

/// Parses `{instance}.log` -> `(instance, None)` or
/// `{instance}.log.{n}` -> `(instance, Some(n))`.
fn parse_log_filename(name: &str) -> Option<(&str, Option<usize>)> {
  if let Some(stem) = name.strip_suffix(".log") {
    return (!stem.is_empty()).then_some((stem, None));
  }
  let (before, suffix) = name.rsplit_once(".log.")?;
  if !before.is_empty() {
    let idx = suffix.parse::<usize>().ok()?;
    Some((before, Some(idx)))
  } else {
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_dir::test_dir;

  fn test_config(
    name: &str,
    max_file_bytes: u64,
    max_files: usize,
  ) -> LogStorageConfig {
    let dir = test_dir(name);
    LogStorageConfig {
      root: dir.join("logs"),
      max_file_bytes,
      max_files,
      retention: Duration::from_secs(60),
    }
  }

  #[test]
  fn timestamps_format_and_split() {
    for (secs, nanos, expected) in [
      (0, 0, "1970-01-01T00:00:00.000000000Z"),
      (951_825_601, 0, "2000-02-29T12:00:01.000000000Z"),
      (1_768_435_200, 1, "2026-01-15T00:00:00.000000001Z"),
      (1_772_236_800, 0, "2026-02-28T00:00:00.000000000Z"),
      (1_797_493_091, 540_474_754, "2026-12-17T07:38:11.540474754Z"),
    ] {
      let ts =
        format_timestamp(UNIX_EPOCH + Duration::new(secs, nanos));
      assert_eq!(ts, expected);
      assert_eq!(ts.len(), TIMESTAMP_LEN);
    }
    let ts = "2026-12-17T07:38:11.540474754Z";
    let stored = format!("{ts} hello world");
    assert_eq!(split_stored_line(&stored), (ts, "hello world"));
    for raw in [
      "plain line",
      "2026-12-17T07:38:11.540474754Z",
      "2026-12-17T07:38:11.540474754X hi",
      "2026-12-17 07:38:11.540474754Z hi",
    ] {
      assert_eq!(split_stored_line(raw), ("", raw));
    }
  }

  #[tokio::test]
  async fn cursor_advance_and_config_bounds() {
    let mut c = RunningCursor {
      uuid: "u".into(),
      last_used_at: "t".into(),
      bytes_read: 0,
      tail_hex: String::new(),
    };
    c.advance(b"");
    assert_eq!(c.bytes_read, 0);
    // Small chunks summing >64 bytes keep exact last 64 bytes.
    c.advance(&[b'a'; 40]);
    c.advance(&[b'b'; 40]);
    assert_eq!(c.bytes_read, 80);
    let tail = hex::decode(&c.tail_hex).unwrap();
    assert_eq!(tail.len(), 64);
    assert_eq!(&tail[..24], &[b'a'; 24]);
    assert_eq!(&tail[24..], &[b'b'; 40]);
    // Single chunk >=64 bytes replaces tail with last 64 bytes.
    c.advance(&[vec![b'c'; 30], vec![b'd'; 64]].concat());
    assert_eq!(c.bytes_read, 174);
    assert_eq!(hex::decode(&c.tail_hex).unwrap(), vec![b'd'; 64]);

    let _fake = crate::incus::fake::FakeIncus::with_config(
      "incus-logs-cfg-bounds",
      |cfg| {
        cfg.incus_log_max_size_mb = 0;
        cfg.incus_log_max_files = 0;
        cfg.incus_log_retention_days = u64::MAX;
      },
    );
    let sc = LogStorageConfig::from_config();
    assert_eq!(sc.max_file_bytes, 1024 * 1024);
    assert_eq!(sc.max_files, 1);
    assert_eq!(sc.retention, Duration::from_secs(u64::MAX));
    drop(_fake);

    let _fake2 = crate::incus::fake::FakeIncus::with_config(
      "incus-logs-cfg-sat",
      |cfg| {
        cfg.incus_log_max_size_mb = u64::MAX;
      },
    );
    assert_eq!(
      LogStorageConfig::from_config().max_file_bytes,
      u64::MAX
    );
  }

  #[test]
  fn path_validation_blocks_traversal() {
    for good in ["app", "my-app", "web-1", "a_b.c"] {
      validate_path_component(good).unwrap();
    }
    for bad in [
      "", ".", "..", ".hidden", "../etc", "a/b", "a\\b", "a..b",
      "a\0b",
    ] {
      validate_path_component(bad).unwrap_err();
    }
  }

  #[test]
  fn rotation_bounds_files_and_sets_private_permissions() {
    let cfg = test_config("incus-logs-rot", 80, 3);
    for n in 1..=4 {
      let ts = format!("2026-12-17T00:00:0{n}.000000000Z");
      append_lines(
        &cfg,
        "app",
        "web-1",
        &ts,
        &[
          format!("batch-{n}-line-a-padding-padding"),
          format!("batch-{n}-line-b-padding-padding"),
        ],
      )
      .unwrap();
    }

    let active = cfg.root.join("app").join("web-1.log");
    let holds = |path: &Path, batch: &str| {
      let text = std::fs::read_to_string(path).unwrap();
      assert_eq!(text.lines().count(), 2, "{text}");
      assert!(text.contains(batch), "{text}");
    };
    holds(&active, "batch-4");
    holds(&rotated_log_path(&active, 1), "batch-3");
    holds(&rotated_log_path(&active, 2), "batch-2");
    assert!(!rotated_log_path(&active, 3).exists());

    let dir_mode = std::fs::metadata(cfg.root.join("app"))
      .unwrap()
      .permissions()
      .mode();
    assert_eq!(dir_mode & 0o777, 0o700);
    let file_mode = std::fs::metadata(rotated_log_path(&active, 1))
      .unwrap()
      .permissions()
      .mode();
    assert_eq!(file_mode & 0o777, 0o600);
  }

  #[test]
  fn one_file_starts_over_when_it_is_full() {
    let cfg = test_config("incus-logs-one", 10, 1);
    let ts = "2026-12-17T00:00:01.000000000Z";
    for line in ["first", "second"] {
      append_lines(&cfg, "app", "web-1", ts, &[line.into()]).unwrap();
    }
    let active = cfg.root.join("app/web-1.log");
    assert_eq!(
      std::fs::read_to_string(&active).unwrap(),
      format!("{ts} second\n")
    );
    assert!(!rotated_log_path(&active, 1).exists());
  }

  #[test]
  fn a_failed_rotation_stores_nothing() {
    let cfg = test_config("incus-logs-rot-fail", 10, 2);
    let ts = "2026-12-17T00:00:01.000000000Z";
    let append = |line: &str| {
      append_lines(&cfg, "app", "web-1", ts, &[line.into()])
    };
    append("first").unwrap();
    let active = cfg.root.join("app/web-1.log");
    let backup = rotated_log_path(&active, 1);
    // A directory can't be removed as a file.
    std::fs::create_dir(&backup).unwrap();
    append("second").unwrap_err();
    std::fs::remove_dir(&backup).unwrap();
    append("second").unwrap();
    let read = |path| std::fs::read_to_string(path).unwrap();
    assert_eq!(read(&backup), format!("{ts} first\n"));
    assert_eq!(read(&active), format!("{ts} second\n"));
  }

  #[test]
  fn a_failed_removal_is_told_and_the_rest_removed() {
    let mut cfg = test_config("incus-logs-rm-fail", 1024, 2);
    cfg.retention = Duration::ZERO;
    let ts = "2026-12-17T00:00:01.000000000Z";
    for project in ["a-gone", "b-gone", "c-gone"] {
      append_lines(&cfg, project, "web-1", ts, &["x".into()])
        .unwrap();
    }
    // Not a log of Komodo: the directory stays, without an error.
    std::fs::write(cfg.root.join("b-gone/notes.txt"), "").unwrap();
    // `remove_dir` doesn't remove what a link points to.
    let target = cfg.root.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, cfg.root.join("d-link"))
      .unwrap();
    let mut state = PersistedState::default();
    let e = cleanup_old_logs(
      &cfg,
      &HashSet::new(),
      &HashSet::new(),
      &mut state,
    )
    .unwrap_err();
    assert!(format!("{e:#}").contains("d-link"), "{e:#}");
    assert!(!cfg.root.join("a-gone").exists());
    assert!(!cfg.root.join("b-gone/web-1.log").exists());
    assert!(cfg.root.join("b-gone/notes.txt").exists());
    assert!(!cfg.root.join("c-gone").exists());
    assert!(target.exists());
  }

  #[test]
  fn cleanup_removes_expired_and_excess_rotated_files() {
    let mut cfg = test_config("incus-logs-cleanup", 1024 * 1024, 2);
    cfg.retention = Duration::ZERO;
    let ts = "2026-12-17T00:00:01.000000000Z";
    append_lines(&cfg, "active-proj", "web-1", ts, &["keep".into()])
      .unwrap();
    // Simulate leftover backups from a previously higher max_files.
    std::fs::write(
      cfg.root.join("active-proj").join("web-1.log.1"),
      "keep-1\n",
    )
    .unwrap();
    std::fs::write(
      cfg.root.join("active-proj").join("web-1.log.2"),
      "drop-2\n",
    )
    .unwrap();
    std::fs::write(
      cfg.root.join("active-proj").join("web-1.log.5"),
      "drop-5\n",
    )
    .unwrap();
    append_lines(&cfg, "gone-proj", "old-1", ts, &["remove".into()])
      .unwrap();

    let active_keys =
      HashSet::from([instance_key("active-proj", "web-1")]);
    let active_projects =
      HashSet::from([String::from("active-proj")]);
    let mut state = PersistedState::default();
    state.instances.insert(
      instance_key("active-proj", "web-1"),
      InstanceMeta::default(),
    );
    state.instances.insert(
      instance_key("gone-proj", "old-1"),
      InstanceMeta::default(),
    );

    cleanup_old_logs(
      &cfg,
      &active_keys,
      &active_projects,
      &mut state,
    )
    .unwrap();

    assert!(cfg.root.join("active-proj").join("web-1.log").is_file());
    assert!(
      cfg.root.join("active-proj").join("web-1.log.1").is_file()
    );
    assert!(
      !cfg.root.join("active-proj").join("web-1.log.2").exists()
    );
    assert!(
      !cfg.root.join("active-proj").join("web-1.log.5").exists()
    );
    assert!(!cfg.root.join("gone-proj").exists());
    assert!(state.instances.contains_key("active-proj/web-1"));
    assert!(!state.instances.contains_key("gone-proj/old-1"));

    // Non-expired inactive file and empty active project dir are kept.
    cfg.retention = Duration::from_secs(3600);
    append_lines(
      &cfg,
      "recent-gone",
      "old-1",
      ts,
      &["keep-recent".into()],
    )
    .unwrap();
    let empty_active = cfg.root.join("empty-active");
    ensure_private_dir(&empty_active).unwrap();
    let active_projects = HashSet::from([
      String::from("active-proj"),
      String::from("empty-active"),
    ]);
    cleanup_old_logs(
      &cfg,
      &active_keys,
      &active_projects,
      &mut state,
    )
    .unwrap();
    assert!(cfg.root.join("recent-gone/old-1.log").is_file());
    assert!(empty_active.is_dir());

    // parse_log_filename rejects malformed names.
    for bad in
      [".log", ".log.1", "app.log.", "app.log.abc", "notes.txt"]
    {
      assert_eq!(parse_log_filename(bad), None, "{bad}");
    }
  }

  #[test]
  fn bad_state_is_error_and_quarantined_by_collector() {
    let cfg = test_config("incus-logs-bad-state", 1024, 2);
    ensure_private_dir(&cfg.root).unwrap();
    std::fs::write(cfg.root.join(STATE_FILE), "{not json").unwrap();

    load_state(&cfg.root).unwrap_err();

    let state = load_state_or_quarantine(&cfg.root);
    assert!(state.instances.is_empty());
    assert!(!cfg.root.join(STATE_FILE).exists());
    assert!(cfg.root.join(BAD_STATE_FILE).is_file());
  }
}
