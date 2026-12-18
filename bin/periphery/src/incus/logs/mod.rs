//! Console log collector for Incus Servers.
//!
//! Polls owned, non-helper instances every 2s, timestamps lines,
//! buffers failed disk writes up to a cap, and serves log/search
//! requests from stored files ([read]).

use std::{
  collections::{HashMap, HashSet, VecDeque},
  time::{Duration, Instant, SystemTime},
};

use futures_util::{StreamExt, stream};

use super::{
  client::{
    CONSOLE_TIMEOUT, ConsoleLog, ConsoleLogError, IncusClient,
    IncusInstance, IncusProject,
  },
  lists::{container_name, is_helper, service_of},
  record::{self, DeployRecord},
};

mod read;
mod store;

pub use read::{
  get_compose_log, get_container_log, search_compose_log,
  search_container_log,
};

use store::{
  LogStorageConfig, PersistedState, RunningCursor, StoppedRead,
  append_lines, cleanup_old_logs, format_timestamp, instance_key,
  load_state_or_quarantine, save_state, validate_path_component,
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Poll faster while a container is writing heavily so we stay below
/// Incus's ~64 KiB `message too long` console buffer cliff.
const FAST_POLL_INTERVAL: Duration = Duration::from_millis(500);
const FAST_POLL_BYTES: usize = 16 * 1024;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(600);
const TRANSIENT_REPORT_AFTER: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_POLLS: usize = 8;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

pub fn spawn_collector() {
  tokio::spawn(async {
    let mut collector =
      Collector::new(LogStorageConfig::from_config());
    loop {
      let busy = collector.poll_once().await;
      let wait = if busy {
        FAST_POLL_INTERVAL
      } else {
        POLL_INTERVAL
      };
      tokio::time::sleep(wait).await;
    }
  });
}

struct Collector {
  config: LogStorageConfig,
  persisted: PersistedState,
  splitters: HashMap<String, LineSplitter>,
  /// In-memory queue of batches waiting for disk write, capped at
  /// `max_pending_bytes`.
  pending_writes: VecDeque<PendingWrite>,
  pending_bytes: usize,
  max_pending_bytes: usize,
  dropped_lines: HashMap<String, usize>,
  console_timeout: Duration,
  transient_report_after: Duration,
  cleanup_interval: Duration,
  transient_since: HashMap<String, Instant>,
  transient_reported: HashSet<String>,
  invalid_names_warned: HashSet<String>,
  last_incus_error: Option<String>,
  last_instance_errors: HashMap<String, String>,
  last_disk_error: Option<String>,
  last_cleanup: Instant,
  #[cfg(test)]
  warnings: Vec<String>,
}

impl Collector {
  fn new(config: LogStorageConfig) -> Self {
    let persisted = load_state_or_quarantine(&config.root);
    let mut splitters = HashMap::new();
    for (key, meta) in &persisted.instances {
      if !meta.partial_hex.is_empty()
        && let Ok(bytes) = hex::decode(&meta.partial_hex)
        && !bytes.is_empty()
      {
        splitters.insert(key.clone(), LineSplitter { buf: bytes });
      }
    }
    Self {
      config,
      persisted,
      splitters,
      pending_writes: VecDeque::new(),
      pending_bytes: 0,
      max_pending_bytes: MAX_PENDING_BYTES,
      dropped_lines: HashMap::new(),
      console_timeout: CONSOLE_TIMEOUT,
      transient_report_after: TRANSIENT_REPORT_AFTER,
      cleanup_interval: CLEANUP_INTERVAL,
      transient_since: HashMap::new(),
      transient_reported: HashSet::new(),
      invalid_names_warned: HashSet::new(),
      last_incus_error: None,
      last_instance_errors: HashMap::new(),
      last_disk_error: None,
      last_cleanup: Instant::now(),
      #[cfg(test)]
      warnings: Vec::new(),
    }
  }

  fn emit_warn(&mut self, msg: String) {
    warn!("{msg}");
    #[cfg(test)]
    self.warnings.push(msg);
  }

  async fn poll_once(&mut self) -> bool {
    let Some((client, records, projects, instances)) =
      self.list_incus().await
    else {
      return false;
    };

    let targets = owned_instances(&records, &projects, &instances);
    let now_ts = format_timestamp(SystemTime::now());
    let (active_keys, active_projects, to_poll, mut state_dirty) =
      self.prepare_polls(&targets, &now_ts);

    let results = self.fetch_consoles(&client, to_poll).await;
    let busy = results.iter().any(|(_, _, res)| {
      matches!(res, Ok(Some(c)) if !c.from_file && c.bytes.len() >= FAST_POLL_BYTES)
    });
    if self.process_results(results) {
      state_dirty = true;
    }

    self
      .flush_to_disk(active_keys, active_projects, state_dirty)
      .await;
    busy
  }

  async fn list_incus(
    &mut self,
  ) -> Option<(
    IncusClient,
    Vec<DeployRecord>,
    Vec<IncusProject>,
    Vec<IncusInstance>,
  )> {
    let client = match IncusClient::new() {
      Ok(c) => c,
      Err(e) => {
        self.report_incus_error(e);
        return None;
      }
    };
    let records = match record::all() {
      Ok(r) => r,
      Err(e) => {
        self.report_incus_error(e);
        return None;
      }
    };
    let (projects, instances) = match tokio::try_join!(
      client.projects(),
      client.all_instances()
    ) {
      Ok(res) => res,
      Err(e) => {
        self.report_incus_error(e);
        return None;
      }
    };
    if self.last_incus_error.take().is_some() {
      info!("Incus log collector reconnected to Incus");
    }
    Some((client, records, projects, instances))
  }

  fn prepare_polls(
    &mut self,
    targets: &[OwnedInstance<'_>],
    now_ts: &str,
  ) -> (HashSet<String>, HashSet<String>, Vec<PollTarget>, bool) {
    let mut active_keys = HashSet::with_capacity(targets.len());
    let mut active_projects = HashSet::new();
    let mut to_poll = Vec::new();
    let mut state_dirty = false;

    for OwnedInstance { record, instance } in targets {
      let key = instance_key(&instance.project, &instance.name);
      if validate_path_component(&instance.project).is_err()
        || validate_path_component(&instance.name).is_err()
      {
        if self.invalid_names_warned.insert(key) {
          self.emit_warn(format!(
            "Incus log collector: skipping instance with invalid name {:?}/{:?}",
            instance.project, instance.name
          ));
        }
        continue;
      }
      active_keys.insert(key.clone());
      active_projects.insert(instance.project.clone());

      let uuid = instance
        .config
        .get("volatile.uuid")
        .cloned()
        .unwrap_or_default();
      let service = service_of(instance).map(str::to_string);
      let display_name = container_name(
        &record.project,
        service.as_deref(),
        &instance.name,
      );

      let mut recreated_flush = None;
      let meta =
        self.persisted.instances.entry(key.clone()).or_default();

      // Recreated instance with the same name: flush old partial line.
      if !meta.uuid.is_empty()
        && !uuid.is_empty()
        && meta.uuid != uuid
      {
        if let Some(splitter) = self.splitters.get_mut(&key)
          && let Some(line) = splitter.flush()
        {
          recreated_flush = Some(PendingWrite {
            key: key.clone(),
            project: instance.project.clone(),
            instance: instance.name.clone(),
            timestamp: now_ts.to_string(),
            lines: vec![line],
            advance: Some(StateAdvance::ClearPartial),
          });
        }
        if meta.stopped_read.take().is_some() {
          state_dirty = true;
        }
        meta.running_cursor = None;
      }

      let updated = store::InstanceMeta {
        compose_project: record.project.clone(),
        incus_project: instance.project.clone(),
        instance_name: instance.name.clone(),
        service,
        container_name: display_name,
        uuid: uuid.clone(),
        stopped_read: meta.stopped_read.clone(),
        running_cursor: meta.running_cursor.clone(),
        partial_hex: meta.partial_hex.clone(),
      };
      if *meta != updated {
        *meta = updated;
        state_dirty = true;
      }

      match instance.status_code {
        // Running, Stopping, Aborting, Freezing, Frozen, Thawed, Ready
        103 | 107 | 108 | 109 | 110 | 111 | 113 => {
          if meta.stopped_read.take().is_some() {
            state_dirty = true;
          }
          to_poll.push(PollTarget {
            key,
            project: instance.project.clone(),
            instance: instance.name.clone(),
            uuid,
            last_used_at: instance.last_used_at.clone(),
          });
        }
        // Stopped, Error
        102 | 112 => {
          let current = StoppedRead {
            uuid: uuid.clone(),
            last_used_at: instance.last_used_at.clone(),
          };
          if meta.stopped_read.as_ref() != Some(&current)
            && !self.pending_writes.iter().any(|b| {
              b.key == key
                && matches!(
                  &b.advance,
                  Some(StateAdvance::Stopped(sr)) if sr == &current
                )
            })
          {
            to_poll.push(PollTarget {
              key,
              project: instance.project.clone(),
              instance: instance.name.clone(),
              uuid,
              last_used_at: instance.last_used_at.clone(),
            });
          }
        }
        _ => {}
      }
      if let Some(batch) = recreated_flush {
        self.enqueue_write(batch);
      }
    }

    // Flush partial lines for instances that vanished since last poll.
    let vanished: Vec<String> = self
      .splitters
      .keys()
      .filter(|k| !active_keys.contains(*k))
      .cloned()
      .collect();
    for key in vanished {
      if let Some(mut splitter) = self.splitters.remove(&key)
        && let Some(line) = splitter.flush()
        && let Some((project, instance)) = key.split_once('/')
      {
        self.enqueue_write(PendingWrite {
          key: key.clone(),
          project: project.to_string(),
          instance: instance.to_string(),
          timestamp: now_ts.to_string(),
          lines: vec![line],
          advance: Some(StateAdvance::ClearPartial),
        });
      }
      self.clear_instance_errors(&key);
    }

    (active_keys, active_projects, to_poll, state_dirty)
  }

  async fn fetch_consoles(
    &self,
    client: &IncusClient,
    to_poll: Vec<PollTarget>,
  ) -> Vec<(
    PollTarget,
    String,
    Result<Option<ConsoleLog>, ConsoleLogError>,
  )> {
    let timeout = self.console_timeout;
    stream::iter(to_poll)
      .map(|target| async move {
        let res = client
          .console_log(&target.project, &target.instance, timeout)
          .await;
        let ts = format_timestamp(SystemTime::now());
        (target, ts, res)
      })
      .buffer_unordered(MAX_CONCURRENT_POLLS)
      .collect()
      .await
  }

  fn process_results(
    &mut self,
    results: Vec<(
      PollTarget,
      String,
      Result<Option<ConsoleLog>, ConsoleLogError>,
    )>,
  ) -> bool {
    let mut state_dirty = false;

    for (target, ts, res) in results {
      match res {
        Ok(None) => {
          self.clear_instance_errors(&target.key);
          if let Some(mut splitter) =
            self.splitters.remove(&target.key)
            && let Some(line) = splitter.flush()
          {
            self.enqueue_write(PendingWrite {
              key: target.key,
              project: target.project,
              instance: target.instance,
              timestamp: ts,
              lines: vec![line],
              advance: Some(StateAdvance::ClearPartial),
            });
          }
        }
        Ok(Some(console)) => {
          self.clear_instance_errors(&target.key);
          if self.handle_console_output(target, ts, console) {
            state_dirty = true;
          }
        }
        Err(ConsoleLogError::MonitorRefused(msg)) => {
          let first = *self
            .transient_since
            .entry(target.key.clone())
            .or_insert_with(Instant::now);
          if first.elapsed() >= self.transient_report_after
            && self.transient_reported.insert(target.key.clone())
          {
            self.emit_warn(format!(
              "Incus log collector ({}): {msg}",
              target.key
            ));
            self.enqueue_error_note(&target, &ts, &msg);
          }
        }
        Err(ConsoleLogError::Other(e)) => {
          self.transient_since.remove(&target.key);
          self.transient_reported.remove(&target.key);
          let msg = format!("{e:#}");
          let is_new =
            self.last_instance_errors.get(&target.key) != Some(&msg);
          if is_new {
            self.emit_warn(format!(
              "Incus log collector ({}): {msg}",
              target.key
            ));
            self
              .last_instance_errors
              .insert(target.key.clone(), msg.clone());
          }
          if is_new || msg.contains("message too long") {
            self.enqueue_error_note(&target, &ts, &msg);
          }
        }
      }
    }

    state_dirty
  }

  fn handle_console_output(
    &mut self,
    target: PollTarget,
    ts: String,
    console: ConsoleLog,
  ) -> bool {
    let current_stopped = StoppedRead {
      uuid: target.uuid,
      last_used_at: target.last_used_at,
    };

    if console.from_file {
      let existing = self.persisted.instances.get(&target.key);
      if existing.is_some_and(|m| {
        m.stopped_read.as_ref() == Some(&current_stopped)
      }) {
        return false;
      }
      // Compute effective cursor including any queued-but-unwritten
      // running batches for this key.
      let cursor = self.effective_cursor(&target.key);
      let unread = stopped_unread_slice(
        &console.bytes,
        cursor.as_ref(),
        &current_stopped.uuid,
        &current_stopped.last_used_at,
      );
      let splitter =
        self.splitters.entry(target.key.clone()).or_default();
      let mut lines = splitter.push(unread);
      if let Some(last) = splitter.flush() {
        lines.push(last);
      }
      if console.truncated {
        lines.push(String::from(
          "[komodo] console log exceeded 4 MiB in a single read; some output was truncated",
        ));
      }
      if lines.is_empty() {
        // Nothing to write to the log file; safe to mark stopped now.
        if let Some(meta) =
          self.persisted.instances.get_mut(&target.key)
        {
          meta.stopped_read = Some(current_stopped);
          meta.partial_hex.clear();
          return true;
        }
        return false;
      }
      self.enqueue_write(PendingWrite {
        key: target.key,
        project: target.project,
        instance: target.instance,
        timestamp: ts,
        lines,
        advance: Some(StateAdvance::Stopped(current_stopped)),
      });
      false
    } else {
      let mut state_dirty = false;
      if let Some(meta) =
        self.persisted.instances.get_mut(&target.key)
        && meta.stopped_read.take().is_some()
      {
        state_dirty = true;
      }
      let splitter =
        self.splitters.entry(target.key.clone()).or_default();
      let mut lines = if !console.bytes.is_empty() {
        splitter.push(&console.bytes)
      } else {
        Vec::new()
      };
      let partial_hex = hex::encode(&splitter.buf);
      if console.truncated {
        lines.push(String::from(
          "[komodo] console log exceeded 4 MiB in a single read; some output was truncated",
        ));
      }
      if console.bytes.is_empty() && lines.is_empty() {
        return state_dirty;
      }
      self.enqueue_write(PendingWrite {
        key: target.key,
        project: target.project,
        instance: target.instance,
        timestamp: ts,
        lines,
        advance: Some(StateAdvance::Running {
          uuid: current_stopped.uuid,
          last_used_at: current_stopped.last_used_at,
          raw_bytes: console.bytes,
          partial_hex,
        }),
      });
      state_dirty
    }
  }

  fn enqueue_error_note(
    &mut self,
    target: &PollTarget,
    ts: &str,
    msg: &str,
  ) {
    let mut lines = Vec::new();
    if let Some(splitter) = self.splitters.get_mut(&target.key)
      && let Some(partial) = splitter.flush()
    {
      lines.push(partial);
    }
    lines.push(format!(
      "[komodo] console log read failed (some output may have been lost): {msg}"
    ));
    self.enqueue_write(PendingWrite {
      key: target.key.clone(),
      project: target.project.clone(),
      instance: target.instance.clone(),
      timestamp: ts.to_string(),
      lines,
      advance: Some(StateAdvance::ClearPartial),
    });
  }

  fn enqueue_write(&mut self, mut batch: PendingWrite) {
    if let Some(dropped) = self.dropped_lines.remove(&batch.key) {
      batch.lines.insert(
        0,
        format!(
          "[komodo] dropped {dropped} lines after disk write failures"
        ),
      );
    }
    let batch_bytes = batch.approx_bytes();
    while self.pending_bytes.saturating_add(batch_bytes)
      > self.max_pending_bytes
      && let Some(oldest) = self.pending_writes.pop_front()
    {
      self.pending_bytes =
        self.pending_bytes.saturating_sub(oldest.approx_bytes());
      if !oldest.lines.is_empty() {
        *self.dropped_lines.entry(oldest.key).or_default() +=
          oldest.lines.len();
      }
    }
    // If a single batch exceeds max_pending_bytes on its own, keep it
    // only while the queue is empty so we don't spin forever.
    self.pending_bytes =
      self.pending_bytes.saturating_add(batch_bytes);
    self.pending_writes.push_back(batch);
  }

  fn effective_cursor(&self, key: &str) -> Option<RunningCursor> {
    let mut cursor = self
      .persisted
      .instances
      .get(key)
      .and_then(|m| m.running_cursor.clone());
    for batch in &self.pending_writes {
      if batch.key != key {
        continue;
      }
      if let Some(StateAdvance::Running {
        uuid,
        last_used_at,
        raw_bytes,
        ..
      }) = &batch.advance
      {
        advance_cursor(&mut cursor, uuid, last_used_at, raw_bytes);
      }
    }
    cursor
  }

  async fn flush_to_disk(
    &mut self,
    active_keys: HashSet<String>,
    active_projects: HashSet<String>,
    mut state_dirty: bool,
  ) {
    let run_cleanup =
      self.last_cleanup.elapsed() >= self.cleanup_interval;
    if run_cleanup {
      self.last_cleanup = Instant::now();
    }
    if self.pending_writes.is_empty() && !state_dirty && !run_cleanup
    {
      return;
    }

    let config = self.config.clone();
    let mut queue = std::mem::take(&mut self.pending_writes);
    self.pending_bytes = 0;

    // Write queued batches in order; stop retrying a key once its
    // write fails so lines stay in order and cursors only advance
    // after disk writes succeed.
    let (succeeded, failed_queue, mut first_err) =
      tokio::task::spawn_blocking(move || {
        let mut succeeded = Vec::new();
        let mut failed_queue = VecDeque::new();
        let mut failed_keys = HashSet::new();
        let mut first_err: Option<String> = None;

        while let Some(batch) = queue.pop_front() {
          if failed_keys.contains(&batch.key) {
            failed_queue.push_back(batch);
            continue;
          }
          match append_lines(
            &config,
            &batch.project,
            &batch.instance,
            &batch.timestamp,
            &batch.lines,
          ) {
            Ok(()) => succeeded.push(batch),
            Err(e) => {
              if first_err.is_none() {
                first_err = Some(format!("{e:#}"));
              }
              failed_keys.insert(batch.key.clone());
              failed_queue.push_back(batch);
            }
          }
        }
        (succeeded, failed_queue, first_err)
      })
      .await
      .unwrap_or_else(|e| {
        (Vec::new(), VecDeque::new(), Some(format!("{e}")))
      });

    for batch in failed_queue {
      self.pending_bytes =
        self.pending_bytes.saturating_add(batch.approx_bytes());
      self.pending_writes.push_back(batch);
    }

    // Apply cursor / stopped_read advances only for written batches.
    for batch in succeeded {
      if let Some(advance) = batch.advance
        && let Some(meta) =
          self.persisted.instances.get_mut(&batch.key)
      {
        match advance {
          StateAdvance::Running {
            uuid,
            last_used_at,
            raw_bytes,
            partial_hex,
          } => {
            apply_running_advance(
              meta,
              &uuid,
              &last_used_at,
              &raw_bytes,
              partial_hex,
            );
          }
          StateAdvance::Stopped(sr) => {
            meta.stopped_read = Some(sr);
            meta.partial_hex.clear();
          }
          StateAdvance::ClearPartial => {
            meta.partial_hex.clear();
          }
        }
        state_dirty = true;
      }
    }

    if state_dirty || run_cleanup {
      let config = self.config.clone();
      let mut state_copy = self.persisted.clone();
      let res = tokio::task::spawn_blocking(move || {
        let mut err: Option<String> = None;
        if run_cleanup
          && let Err(e) = cleanup_old_logs(
            &config,
            &active_keys,
            &active_projects,
            &mut state_copy,
          )
        {
          err = Some(format!("{e:#}"));
        }
        if let Err(e) = save_state(&config.root, &state_copy)
          && err.is_none()
        {
          err = Some(format!("{e:#}"));
        }
        (err, run_cleanup.then_some(state_copy))
      })
      .await;
      match res {
        Ok((err, cleaned)) => {
          if let Some(state) = cleaned {
            self.persisted = state;
          }
          if first_err.is_none() {
            first_err = err;
          }
        }
        Err(e) => {
          if first_err.is_none() {
            first_err = Some(format!("{e}"));
          }
        }
      }
    }

    match first_err {
      Some(err) => {
        if self.last_disk_error.as_deref() != Some(err.as_str()) {
          self.emit_warn(format!("Incus log storage error: {err}"));
          self.last_disk_error = Some(err);
        }
      }
      None => {
        if self.last_disk_error.take().is_some() {
          info!("Incus log storage recovered");
        }
      }
    }
  }

  fn clear_instance_errors(&mut self, key: &str) {
    self.last_instance_errors.remove(key);
    self.transient_since.remove(key);
    self.transient_reported.remove(key);
  }

  fn report_incus_error(&mut self, err: anyhow::Error) {
    let msg = format!("{err:#}");
    if self.last_incus_error.as_deref() != Some(msg.as_str()) {
      self.emit_warn(format!("Incus log collector: {msg}"));
      self.last_incus_error = Some(msg);
    }
  }
}

fn advance_cursor(
  cursor: &mut Option<RunningCursor>,
  uuid: &str,
  last_used_at: &str,
  raw_bytes: &[u8],
) {
  let c = match cursor.as_mut() {
    Some(c) if c.uuid == uuid && c.last_used_at == last_used_at => c,
    _ => cursor.insert(RunningCursor {
      uuid: uuid.to_string(),
      last_used_at: last_used_at.to_string(),
      bytes_read: 0,
      tail_hex: String::new(),
    }),
  };
  c.advance(raw_bytes);
}

fn apply_running_advance(
  meta: &mut store::InstanceMeta,
  uuid: &str,
  last_used_at: &str,
  raw_bytes: &[u8],
  partial_hex: String,
) {
  advance_cursor(
    &mut meta.running_cursor,
    uuid,
    last_used_at,
    raw_bytes,
  );
  meta.partial_hex = partial_hex;
}

struct PollTarget {
  key: String,
  project: String,
  instance: String,
  uuid: String,
  last_used_at: String,
}

enum StateAdvance {
  Running {
    uuid: String,
    last_used_at: String,
    raw_bytes: Vec<u8>,
    partial_hex: String,
  },
  Stopped(StoppedRead),
  ClearPartial,
}

struct PendingWrite {
  key: String,
  project: String,
  instance: String,
  timestamp: String,
  lines: Vec<String>,
  advance: Option<StateAdvance>,
}

impl PendingWrite {
  fn approx_bytes(&self) -> usize {
    let lines: usize = self.lines.iter().map(|l| l.len() + 32).sum();
    let raw = match &self.advance {
      Some(StateAdvance::Running { raw_bytes, .. }) => {
        raw_bytes.len()
      }
      _ => 0,
    };
    lines + raw + 64
  }
}

pub(super) struct OwnedInstance<'a> {
  pub(super) record: &'a DeployRecord,
  pub(super) instance: &'a IncusInstance,
}

pub(super) fn owned_instances<'a>(
  records: &'a [DeployRecord],
  projects: &[IncusProject],
  instances: &'a [IncusInstance],
) -> Vec<OwnedInstance<'a>> {
  let own: HashMap<&str, &DeployRecord> = records
    .iter()
    .filter(|record| projects.iter().any(|p| record.owns(p)))
    .map(|record| (record.incus_project.as_str(), record))
    .collect();
  instances
    .iter()
    .filter_map(|instance| {
      let record = own.get(instance.project.as_str())?;
      if is_helper(instance) {
        return None;
      }
      Some(OwnedInstance { record, instance })
    })
    .collect()
}

/// Returns the unread suffix of a stopped container's `console.log`.
///
/// On Incus 7.7, an OCI container's `console.log` holds cumulative
/// output of the run even after running polls drained the ring buffer.
/// 1. Fast path: `bytes_read` aligns with `tail` -> slice after it.
/// 2. Overflow path: >128 KiB was dropped between polls so `bytes_read`
///    no longer aligns -> search for the last occurrence of `tail` and
///    continue after it.
/// 3. Not found for the same run: either `console.log` holds only
///    unread bytes flushed on exit (non-cumulative case) or >128 KiB
///    was written after our last poll so all of `console.log` is newer
///    than `tail`. Returning `bytes` avoids losing final output.
fn stopped_unread_slice<'a>(
  bytes: &'a [u8],
  cursor: Option<&RunningCursor>,
  uuid: &str,
  last_used_at: &str,
) -> &'a [u8] {
  let Some(cursor) = cursor else {
    return bytes;
  };
  if cursor.uuid != uuid
    || cursor.last_used_at != last_used_at
    || cursor.bytes_read == 0
  {
    return bytes;
  }
  let Ok(tail) = hex::decode(&cursor.tail_hex) else {
    return bytes;
  };
  if tail.is_empty() {
    return bytes;
  }
  if bytes.len() >= cursor.bytes_read
    && cursor.bytes_read >= tail.len()
    && bytes[cursor.bytes_read - tail.len()..cursor.bytes_read]
      == tail[..]
  {
    return &bytes[cursor.bytes_read..];
  }
  if let Some(pos) = rfind_slice(bytes, &tail) {
    return &bytes[pos + tail.len()..];
  }
  bytes
}

fn rfind_slice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  if needle.len() > haystack.len() {
    return None;
  }
  haystack
    .windows(needle.len())
    .rposition(|window| window == needle)
}

#[derive(Debug, Default)]
struct LineSplitter {
  buf: Vec<u8>,
}

impl LineSplitter {
  fn push(&mut self, mut bytes: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    while !bytes.is_empty() {
      if let Some(nl) = bytes.iter().position(|&b| b == b'\n') {
        self.append_capped(&bytes[..nl], &mut lines);
        if self.buf.last() == Some(&b'\r') {
          self.buf.pop();
        }
        lines.push(String::from_utf8_lossy(&self.buf).into_owned());
        self.buf.clear();
        bytes = &bytes[nl + 1..];
      } else {
        self.append_capped(bytes, &mut lines);
        break;
      }
    }
    lines
  }

  fn append_capped(
    &mut self,
    mut segment: &[u8],
    lines: &mut Vec<String>,
  ) {
    while !segment.is_empty() {
      let space = MAX_LINE_BYTES.saturating_sub(self.buf.len());
      if segment.len() < space {
        self.buf.extend_from_slice(segment);
        break;
      }
      self.buf.extend_from_slice(&segment[..space]);
      segment = &segment[space..];
      let cut = safe_utf8_cut(&self.buf);
      lines
        .push(String::from_utf8_lossy(&self.buf[..cut]).into_owned());
      self.buf.drain(..cut);
    }
  }

  fn flush(&mut self) -> Option<String> {
    if self.buf.is_empty() {
      return None;
    }
    if self.buf.last() == Some(&b'\r') {
      self.buf.pop();
    }
    let line = String::from_utf8_lossy(&self.buf).into_owned();
    self.buf.clear();
    Some(line)
  }
}

fn safe_utf8_cut(buf: &[u8]) -> usize {
  if buf.is_empty() {
    return 0;
  }
  let check_start = buf.len().saturating_sub(4);
  match std::str::from_utf8(&buf[check_start..]) {
    Ok(_) => buf.len(),
    Err(e) => {
      if e.error_len().is_none() {
        let cut = check_start + e.valid_up_to();
        if cut > 0 { cut } else { buf.len() }
      } else {
        buf.len()
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::incus::{
    fake::FakeIncus,
    logs::store::{BAD_STATE_FILE, STATE_FILE},
    record::{ComposeFiles, tests::record},
  };

  /// Creates an owned project in FakeIncus with a matching deploy record.
  /// Deploys `project` as Komodo does: writes its record and creates
  /// the marked Incus project in `fake`.
  async fn make_owned_project(fake: &FakeIncus, project: &str) {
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

  fn read_stored(
    fake: &FakeIncus,
    project: &str,
    inst: &str,
  ) -> Vec<String> {
    let path = fake
      .path("root/incus/logs")
      .join(project)
      .join(format!("{inst}.log"));
    let Ok(raw) = std::fs::read_to_string(path) else {
      return Vec::new();
    };
    raw
      .lines()
      .map(|l| store::split_stored_line(l).1.to_string())
      .collect()
  }

  #[tokio::test]
  async fn collector_running_then_stopped_without_duplicates_or_loss()
  {
    let fake = FakeIncus::start("logs-run-stop");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-1",
      }),
    );

    let mut c = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"line-1\r\nline-2\r\n");
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["line-1", "line-2"]
    );

    // Final line printed right before stop, never seen while running.
    fake.write_console("app", "web-1", b"final-line\r\n");
    fake.stop_instance("app", "web-1");
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["line-1", "line-2", "final-line"]
    );
  }

  #[tokio::test]
  async fn collector_captures_container_stopped_before_first_poll() {
    let fake = FakeIncus::start("logs-quick-exit");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "job-1",
      json!({
        "user.label.incus-compose.service": "job",
        "volatile.uuid": "uuid-job",
      }),
    );
    fake.write_console("app", "job-1", b"boot\r\ndone\r\n");
    fake.stop_instance("app", "job-1");

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(read_stored(&fake, "app", "job-1"), ["boot", "done"]);
  }

  #[tokio::test]
  async fn collector_recreate_with_same_name_flushes_and_continues() {
    let fake = FakeIncus::start("logs-recreate");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-old",
      }),
    );
    let mut c = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"old-line\r\nold-partial");
    c.poll_once().await;
    assert_eq!(read_stored(&fake, "app", "web-1"), ["old-line"]);

    fake.set_instance_uuid(
      "app",
      "web-1",
      "uuid-new",
      "2026-12-17T08:00:00.000000000Z",
    );
    fake.set_console_raw(
      "app",
      "web-1",
      b"new-line\r\n",
      b"new-line\r\n",
    );
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["old-line", "old-partial", "new-line"]
    );
  }

  #[tokio::test]
  async fn collector_overflow_avoids_duplicates_on_stop() {
    let fake = FakeIncus::start("logs-overflow");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-ov",
      }),
    );
    let mut c = Collector::new(LogStorageConfig::from_config());
    let anchor = b"unique-anchor-line-0123456789abcdefghijklmnopqrstuvwxyz-end\r\n";
    // Simulate a ring buffer overflow where console.log has extra
    // dropped bytes before `anchor`, so bytes_read != file offset.
    let mut file_bytes = b"dropped-during-overflow\r\n".to_vec();
    file_bytes.extend_from_slice(anchor);
    fake.set_console_raw("app", "web-1", anchor, &file_bytes);
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["unique-anchor-line-0123456789abcdefghijklmnopqrstuvwxyz-end"]
    );

    // Now container prints one more line and stops.
    file_bytes.extend_from_slice(b"after-anchor\r\n");
    fake.set_console_raw("app", "web-1", b"", &file_bytes);
    fake.stop_instance("app", "web-1");
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      [
        "unique-anchor-line-0123456789abcdefghijklmnopqrstuvwxyz-end",
        "after-anchor"
      ]
    );
  }

  #[tokio::test]
  async fn collector_buffers_write_failure_and_recovers() {
    let fake = FakeIncus::start("logs-write-fail");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-wf",
      }),
    );

    // Block log directory creation with a regular file (fails even as root).
    let logs_root = fake.path("root/incus/logs");
    std::fs::create_dir_all(logs_root.parent().unwrap()).unwrap();
    std::fs::write(&logs_root, "blocker").unwrap();

    let mut c = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"buffered-1\r\n");
    c.poll_once().await;
    assert!(c.last_disk_error.is_some());
    assert!(!c.pending_writes.is_empty());

    // Stop container while disk is still blocked; cursor must not
    // have persisted ahead of the unwritten lines.
    fake.write_console("app", "web-1", b"buffered-2\r\n");
    fake.stop_instance("app", "web-1");
    c.poll_once().await;

    // Remove blocker: next tick flushes everything in order.
    std::fs::remove_file(&logs_root).unwrap();
    c.poll_once().await;
    assert!(c.last_disk_error.is_none());
    assert!(c.pending_writes.is_empty());
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["buffered-1", "buffered-2"]
    );
  }

  #[tokio::test]
  async fn collector_drops_oldest_when_pending_cap_exceeded() {
    let fake = FakeIncus::start("logs-pending-cap");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u-cap" }),
    );
    let logs_root = fake.path("root/incus/logs");
    std::fs::create_dir_all(logs_root.parent().unwrap()).unwrap();
    std::fs::write(&logs_root, "blocker").unwrap();

    let mut c = Collector::new(LogStorageConfig::from_config());
    // Exact fit for first batch: 2*(5+32) + 14 (raw_bytes) + 64 = 152 bytes.
    c.max_pending_bytes = 152;

    fake.write_console("app", "web-1", b"old-1\r\nold-2\r\n");
    c.poll_once().await;
    assert!(c.dropped_lines.is_empty());

    fake.write_console("app", "web-1", b"mid-1\r\nmid-2\r\n");
    c.poll_once().await;
    fake.write_console("app", "web-1", b"new-1\r\n");
    c.poll_once().await;

    std::fs::remove_file(&logs_root).unwrap();
    c.poll_once().await;

    let lines = read_stored(&fake, "app", "web-1");
    assert!(
      lines.iter().any(|l| {
        l == "[komodo] dropped 3 lines after disk write failures"
          || l == "[komodo] dropped 4 lines after disk write failures"
          || l == "[komodo] dropped 2 lines after disk write failures"
      }),
      "{lines:?}"
    );
    // Count must not be 0 (catches += mutated to *=).
    assert!(
      !lines.iter().any(|l| l.contains("dropped 0 lines")),
      "{lines:?}"
    );
    assert!(lines.iter().any(|l| l == "new-1"), "{lines:?}");

    // Partial-only batch accounts for raw_bytes in approx_bytes.
    let p = PendingWrite {
      key: "app/web-1".into(),
      project: "app".into(),
      instance: "web-1".into(),
      timestamp: String::new(),
      lines: Vec::new(),
      advance: Some(StateAdvance::Running {
        uuid: "u".into(),
        last_used_at: "t".into(),
        raw_bytes: vec![b'a'; 500],
        partial_hex: String::new(),
      }),
    };
    assert_eq!(p.approx_bytes(), 564);
  }

  #[tokio::test]
  async fn collector_warnings_are_once_only_and_invalid_names_skipped()
   {
    let fake = FakeIncus::start("logs-warnings");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u-w" }),
    );
    fake.instance(
      "app",
      ".invalid",
      json!({ "user.label.incus-compose.service": "bad", "volatile.uuid": "u-b" }),
    );
    fake.requests();

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.transient_report_after = Duration::from_millis(20);

    // Invalid instance name is skipped and warned only once.
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(
      c.warnings
        .iter()
        .filter(|m| m.contains("invalid name"))
        .count(),
      1,
      "{:?}",
      c.warnings
    );
    assert!(
      fake.requests().iter().all(|r| !r.contains(".invalid")),
      "invalid instance name should never be polled"
    );

    // Incus list error warned once across repeated polls; warned again after recovery.
    c.warnings.clear();
    fake.set("broken-GET-instances", "");
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    fake.unset("broken-GET-instances");
    c.poll_once().await;
    fake.set("broken-GET-instances", "");
    c.poll_once().await;
    assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);
    fake.unset("broken-GET-instances");

    // Instance 500 error warned once; after recovery (clear_instance_errors), warned again.
    c.warnings.clear();
    fake.set("console-500-app-web-1", "boom");
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    fake.unset("console-500-app-web-1");
    c.poll_once().await;
    fake.set("console-500-app-web-1", "boom");
    c.poll_once().await;
    assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);
    fake.unset("console-500-app-web-1");

    // Disk error warned once across repeated failures.
    c.warnings.clear();
    let logs_root = fake.path("root/incus/logs");
    std::fs::remove_dir_all(&logs_root).unwrap();
    std::fs::write(&logs_root, "blocker").unwrap();
    fake.write_console("app", "web-1", b"x\r\n");
    c.poll_once().await;
    c.poll_once().await;
    assert_eq!(
      c.warnings
        .iter()
        .filter(|m| m.contains("storage error"))
        .count(),
      1,
      "{:?}",
      c.warnings
    );
    std::fs::remove_file(&logs_root).unwrap();
  }

  #[tokio::test]
  async fn collector_busy_threshold_cursor_resets_metadata_and_cleanup()
   {
    let fake = FakeIncus::start("logs-busy-cursor-cleanup");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u1" }),
    );
    let mut c = Collector::new(LogStorageConfig::from_config());
    assert_eq!(c.max_pending_bytes, 4 * 1024 * 1024);

    // Busy threshold: <16 KiB -> false, >=16 KiB -> true.
    fake.write_console("app", "web-1", &vec![b'a'; 16 * 1024 - 2]);
    fake.write_console("app", "web-1", b"\n");
    assert!(!c.poll_once().await);
    fake.write_console("app", "web-1", &vec![b'b'; 16 * 1024 - 1]);
    fake.write_console("app", "web-1", b"\n");
    assert!(c.poll_once().await);

    // Two consecutive running polls accumulate bytes_read.
    let bytes_after_two = c
      .persisted
      .instances
      .get("app/web-1")
      .unwrap()
      .running_cursor
      .as_ref()
      .unwrap()
      .bytes_read;
    assert_eq!(bytes_after_two, 32 * 1024 - 1);

    // Restart with same uuid + new last_used_at resets bytes_read.
    fake.set_instance_uuid(
      "app",
      "web-1",
      "u1",
      "2026-12-17T09:00:00Z",
    );
    fake.set_console_raw(
      "app",
      "web-1",
      b"restarted\r\n",
      b"restarted\r\n",
    );
    c.poll_once().await;
    assert_eq!(
      c.persisted
        .instances
        .get("app/web-1")
        .unwrap()
        .running_cursor
        .as_ref()
        .unwrap()
        .bytes_read,
      11
    );

    // Metadata update (service changed) persists to state.json.
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "frontend", "volatile.uuid": "u1" }),
    );
    c.poll_once().await;
    let state =
      store::load_state(&fake.path("root/incus/logs")).unwrap();
    assert_eq!(
      state.instances["app/web-1"].service.as_deref(),
      Some("frontend")
    );

    // Stopped container with empty console.log persists stopped_read so 2nd poll skips /console.
    fake.instance(
      "app",
      "empty-1",
      json!({ "user.label.incus-compose.service": "empty", "volatile.uuid": "u-empty" }),
    );
    fake.stop_instance("app", "empty-1");
    c.poll_once().await;
    fake.requests();
    c.poll_once().await;
    assert!(
      fake
        .requests()
        .iter()
        .all(|r| !r.contains("empty-1/console")),
      "empty stopped container should not be re-polled"
    );

    // Cleanup only runs once cleanup_interval has elapsed, even with no writes.
    let stale_dir = fake.path("root/incus/logs/stale");
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::write(stale_dir.join("old-1.log"), "old\n").unwrap();
    c.config.retention = Duration::ZERO;
    c.cleanup_interval = Duration::from_secs(3600);
    c.poll_once().await;
    assert!(stale_dir.exists());

    c.cleanup_interval = Duration::ZERO;
    c.poll_once().await;
    assert!(!stale_dir.exists());
  }

  #[tokio::test]
  async fn collector_restart_preserves_partial_line() {
    let fake = FakeIncus::start("logs-partial-restart");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-pr",
      }),
    );

    let mut c1 = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"first\r\nhalf-");
    c1.poll_once().await;
    assert_eq!(read_stored(&fake, "app", "web-1"), ["first"]);
    drop(c1);

    // New collector simulating Periphery restart.
    let mut c2 = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"line\r\n");
    c2.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["first", "half-line"]
    );

    // Partial-only poll (no newline at all) also survives restart.
    fake.write_console("app", "web-1", b"only-partial-");
    c2.poll_once().await;
    drop(c2);
    let mut c3 = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"done\r\n");
    c3.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["first", "half-line", "only-partial-done"]
    );
  }

  #[tokio::test]
  async fn collector_vanished_instance_flushes_partial_line() {
    let fake = FakeIncus::start("logs-vanish");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({
        "user.label.incus-compose.service": "web",
        "volatile.uuid": "uuid-v",
      }),
    );
    let mut c = Collector::new(LogStorageConfig::from_config());
    fake.write_console("app", "web-1", b"dangling-partial");
    c.poll_once().await;
    assert!(read_stored(&fake, "app", "web-1").is_empty());

    fake.remove_instance("app", "web-1");
    c.poll_once().await;
    assert_eq!(
      read_stored(&fake, "app", "web-1"),
      ["dangling-partial"]
    );
  }

  #[tokio::test]
  async fn collector_handles_404_500_persistent_refused_and_timeout()
  {
    let fake = FakeIncus::start("logs-errors");
    make_owned_project(&fake, "app").await;
    for name in ["gone-1", "err-1", "refused-1", "slow-1", "fast-1"] {
      fake.instance(
        "app",
        name,
        json!({
          "user.label.incus-compose.service": name.trim_end_matches("-1"),
          "volatile.uuid": format!("uuid-{name}"),
        }),
      );
    }
    fake.set("console-404-app-gone-1", "");
    fake.set("console-500-app-err-1", "message too long");
    fake.set("console-500-app-refused-1", "connection refused");
    fake.set("console-slow-app-slow-1", "400");
    fake.write_console("app", "fast-1", b"fast-ok\r\n");

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.console_timeout = Duration::from_millis(120);
    c.transient_report_after = Duration::from_millis(50);

    c.poll_once().await;
    // Fast instance was not blocked by slow-1 timing out.
    assert_eq!(read_stored(&fake, "app", "fast-1"), ["fast-ok"]);
    // 404 is silent.
    assert!(read_stored(&fake, "app", "gone-1").is_empty());
    // 500 message too long recorded a [komodo] note.
    let err_lines = read_stored(&fake, "app", "err-1");
    assert!(
      err_lines.iter().any(|l| l.contains("message too long")),
      "{err_lines:?}"
    );
    // Timeout recorded a [komodo] note.
    let slow_lines = read_stored(&fake, "app", "slow-1");
    assert!(
      slow_lines.iter().any(|l| l.contains("[komodo]")),
      "{slow_lines:?}"
    );
    // Brief connection refused is not reported yet.
    assert!(read_stored(&fake, "app", "refused-1").is_empty());

    // After transient_report_after elapses, persistent connection refused is reported once.
    tokio::time::sleep(Duration::from_millis(60)).await;
    c.poll_once().await;
    c.poll_once().await;
    let refused_lines = read_stored(&fake, "app", "refused-1");
    assert_eq!(refused_lines.len(), 1, "{refused_lines:?}");
    assert!(refused_lines[0].contains("connection refused"));
  }

  #[tokio::test]
  async fn collector_never_reads_foreign_project_console() {
    let fake = FakeIncus::start("logs-foreign");
    make_owned_project(&fake, "own").await;
    fake.instance(
      "own",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u-own" }),
    );
    fake.write_console("own", "web-1", b"own-ok\r\n");

    fake.project("foreign", None);
    fake.instance(
      "foreign",
      "app-1",
      json!({ "user.label.incus-compose.service": "app", "volatile.uuid": "u-for" }),
    );
    fake.write_console("foreign", "app-1", b"secret\r\n");
    fake.requests();

    let mut c = Collector::new(LogStorageConfig::from_config());
    c.poll_once().await;

    let reqs = fake.requests();
    assert!(
      reqs.iter().all(|r| !r.contains("foreign")),
      "foreign console was touched: {reqs:?}"
    );
    assert_eq!(read_stored(&fake, "own", "web-1"), ["own-ok"]);
    assert!(!fake.path("root/incus/logs/foreign").exists());
  }

  #[tokio::test]
  async fn collector_quarantines_invalid_state_json_and_continues() {
    let fake = FakeIncus::start("logs-bad-state-collector");
    make_owned_project(&fake, "app").await;
    fake.instance(
      "app",
      "web-1",
      json!({ "user.label.incus-compose.service": "web", "volatile.uuid": "u1" }),
    );
    fake.write_console("app", "web-1", b"after-bad\r\n");

    let logs_root = fake.path("root/incus/logs");
    std::fs::create_dir_all(&logs_root).unwrap();
    std::fs::write(logs_root.join(STATE_FILE), "{corrupt").unwrap();

    let mut c = Collector::new(LogStorageConfig::from_config());
    assert!(logs_root.join(BAD_STATE_FILE).is_file());
    c.poll_once().await;
    assert_eq!(read_stored(&fake, "app", "web-1"), ["after-bad"]);
  }

  #[test]
  fn line_splitter_handles_chunks_crlf_utf8_and_long_lines() {
    let mut s = LineSplitter::default();
    assert_eq!(s.push(b"hello"), Vec::<String>::new());
    assert_eq!(s.push(b" world\r"), Vec::<String>::new());
    assert_eq!(
      s.push(b"\nsecond\r\n"),
      vec!["hello world", "second"]
    );

    // `€` = E2 82 AC split across reads.
    assert_eq!(s.push(&[0xE2, 0x82]), Vec::<String>::new());
    assert_eq!(s.push(&[0xAC, b'!', b'\n']), vec!["€!"]);

    assert_eq!(
      s.push(&[b'a', 0xFF, b'b', b'\n']),
      vec!["a\u{FFFD}b"]
    );

    // 2000-byte line is well below 64 KiB and must not be split.
    let med = format!("{}\n", "m".repeat(2000));
    assert_eq!(s.push(med.as_bytes()), vec!["m".repeat(2000)]);

    let mut long = vec![b'x'; MAX_LINE_BYTES - 1];
    long.extend_from_slice("€tail\n".as_bytes());
    let parts = s.push(&long);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].len(), MAX_LINE_BYTES - 1);
    assert_eq!(parts[1], "€tail");

    assert_eq!(s.push(b"last-partial\r"), Vec::<String>::new());
    assert_eq!(s.flush().as_deref(), Some("last-partial"));
    assert_eq!(s.flush(), None);
  }

  #[test]
  fn ownership_filtering_excludes_foreign_and_helpers() {
    let own_rec = record("ktest");
    let projects = vec![
      IncusProject {
        name: "ktest".into(),
        config: [("user.komodo.record".into(), own_rec.id.clone())]
          .into(),
      },
      IncusProject {
        name: "foreign".into(),
        ..Default::default()
      },
      IncusProject {
        name: "incus-compose".into(),
        ..Default::default()
      },
    ];
    let instances = vec![
      IncusInstance {
        name: "web-1".into(),
        project: "ktest".into(),
        ..Default::default()
      },
      IncusInstance {
        name: "temp-1".into(),
        project: "ktest".into(),
        config: [("user.incus-compose.temp".into(), "true".into())]
          .into(),
        ..Default::default()
      },
      IncusInstance {
        name: "app-1".into(),
        project: "foreign".into(),
        ..Default::default()
      },
      IncusInstance {
        name: "ic-healthd".into(),
        project: "incus-compose".into(),
        config: [("user.healthcheck.daemon".into(), "true".into())]
          .into(),
        ..Default::default()
      },
    ];
    let records = [own_rec];
    let owned = owned_instances(&records, &projects, &instances);
    let names: Vec<_> = owned
      .iter()
      .map(|o| {
        (o.instance.project.as_str(), o.instance.name.as_str())
      })
      .collect();
    assert_eq!(names, [("ktest", "web-1")]);
  }

  #[test]
  fn stopped_unread_slice_handles_cumulative_overflow_and_new_runs() {
    let mut cursor = RunningCursor {
      uuid: "u1".into(),
      last_used_at: "t1".into(),
      bytes_read: 0,
      tail_hex: String::new(),
    };
    cursor.advance(b"line-1\r\n");
    cursor.advance(b"line-2\r\n");

    assert_eq!(
      stopped_unread_slice(
        b"line-1\r\nline-2\r\n",
        Some(&cursor),
        "u1",
        "t1"
      ),
      b""
    );
    assert_eq!(
      stopped_unread_slice(
        b"line-1\r\nline-2\r\nfinal\r\n",
        Some(&cursor),
        "u1",
        "t1"
      ),
      b"final\r\n"
    );
    // Overflow: console.log has extra dropped bytes before line-2, so
    // bytes_read doesn't match the offset, but tail is still found.
    assert_eq!(
      stopped_unread_slice(
        b"dropped-gap\r\nline-1\r\nline-2\r\nafter-overflow\r\n",
        Some(&cursor),
        "u1",
        "t1"
      ),
      b"after-overflow\r\n"
    );
    // Unread-only or completely newer console.log -> returns all.
    assert_eq!(
      stopped_unread_slice(
        b"only-after-poll\r\n",
        Some(&cursor),
        "u1",
        "t1"
      ),
      b"only-after-poll\r\n"
    );
    // Repeated identical line: fast path at bytes_read keeps the 2nd
    // occurrence, whereas falling through to rfind_slice would drop it.
    let mut rep = RunningCursor {
      uuid: "u1".into(),
      last_used_at: "t1".into(),
      bytes_read: 0,
      tail_hex: String::new(),
    };
    rep.advance(b"ping\r\n");
    assert_eq!(
      stopped_unread_slice(
        b"ping\r\nping\r\n",
        Some(&rep),
        "u1",
        "t1"
      ),
      b"ping\r\n"
    );
    // Overflow where bytes_read > bytes.len() and bytes == tail -> empty.
    rep.bytes_read = 100;
    assert_eq!(
      stopped_unread_slice(b"ping\r\n", Some(&rep), "u1", "t1"),
      b""
    );
    // Shorter than tail -> returns all.
    assert_eq!(
      stopped_unread_slice(b"hi\r\n", Some(&rep), "u1", "t1"),
      b"hi\r\n"
    );
    // New run -> returns all.
    assert_eq!(
      stopped_unread_slice(
        b"line-1\r\nline-2\r\n",
        Some(&cursor),
        "u1",
        "t2"
      ),
      b"line-1\r\nline-2\r\n"
    );
  }
}
