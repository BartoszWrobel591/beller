use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, Row};

use crate::address::percent_encode;
use crate::config::home;
use crate::contract::{self, UtcTime, each_row};
use crate::engine::{Run, RunEnd, RunState, Thread, UserRequest};

pub const VERIFIED_DATABASE_VERSION: i64 = 164;

const BUSY_DATABASE_TIMEOUT: Duration = Duration::from_secs(2);

const WATCHED_THREADS_QUERY: &str = "
WITH RECURSIVE
visible_runs AS NOT MATERIALIZED (
  SELECT r.run_id, r.thread_id, r.ordinal, r.status, r.requested_at, r.payload_json
  FROM orchestration_v2_projection_runs r
  WHERE r.status = 'failed' OR NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_messages idle_compaction_prompt
    WHERE idle_compaction_prompt.message_id = json_extract(r.payload_json, '$.userMessageId')
      AND json_extract(idle_compaction_prompt.payload_json, '$.idleCompaction') IS NOT NULL)
),
thread_facts AS (
  SELECT
    t.thread_id, t.project_id, t.title, t.created_at, t.updated_at, t.payload_json,
    t.active_provider_thread_id,
    (t.deleted_at IS NOT NULL OR t.archived_at IS NOT NULL) AS is_deleted_or_archived,
    json_extract(t.payload_json, '$.lineage.parentThreadId') AS parent_thread_id,
    json_extract(t.payload_json, '$.lineage.relationshipToParent') AS relationship_to_parent,
    json_extract(t.payload_json, '$.lineage.sideChat') IS 1 AS is_side_chat,
    (json_extract(t.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      AND json_extract(t.payload_json, '$.creationSource') IS NOT 'provider') AS is_t3_subagent,
    (SELECT active.run_id FROM visible_runs active
      WHERE active.thread_id = t.thread_id
        AND active.status IN ('preparing', 'starting', 'running', 'waiting')
      ORDER BY active.ordinal DESC LIMIT 1) AS active_run_id,
    (SELECT presented.run_id FROM visible_runs presented
      WHERE presented.thread_id = t.thread_id
        AND NOT (presented.status = 'queued'
                 AND json_extract(presented.payload_json, '$.queueHeld') IS 1)
        AND NOT (presented.status = 'cancelled'
                 AND json_extract(presented.payload_json, '$.startedAt') IS NULL)
      ORDER BY presented.ordinal DESC LIMIT 1) AS latest_presented_run_id,
    (SELECT approval.created_at || ' ' || approval.runtime_request_id
      FROM orchestration_v2_projection_runtime_requests approval
      WHERE approval.thread_id = t.thread_id AND approval.status = 'pending'
        AND approval.kind NOT IN ('user_input', 'auth_refresh')
      ORDER BY approval.created_at DESC, approval.runtime_request_id DESC
      LIMIT 1) AS pending_approval,
    (SELECT question.created_at || ' ' || question.runtime_request_id
      FROM orchestration_v2_projection_runtime_requests question
      WHERE question.thread_id = t.thread_id AND question.status = 'pending'
        AND question.kind = 'user_input'
      ORDER BY question.created_at DESC, question.runtime_request_id DESC
      LIMIT 1) AS pending_question,
    (SELECT coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at) || ' ' || card.turn_item_id
      FROM orchestration_v2_projection_turn_items card
      WHERE card.thread_id = t.thread_id AND card.status = 'waiting'
        AND card.type IN ('secret_request', 'link_request')
        AND ((card.type = 'secret_request' AND EXISTS (
                SELECT 1 FROM orchestration_v2_projection_runs run_of_card
                WHERE run_of_card.run_id = card.run_id
                  AND run_of_card.status IN ('preparing', 'starting', 'running', 'waiting')))
          OR (card.type = 'link_request'
              AND NOT EXISTS (
                SELECT 1 FROM visible_runs later_completed_run
                WHERE later_completed_run.thread_id = card.thread_id
                  AND later_completed_run.status = 'completed'
                  AND later_completed_run.requested_at
                    > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at))
              AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_projection_messages later_user_message
                WHERE later_user_message.thread_id = card.thread_id
                  AND later_user_message.role = 'user'
                  AND json_extract(later_user_message.payload_json, '$.createdBy') = 'user'
                  AND json_extract(later_user_message.payload_json, '$.scheduledTaskId') IS NULL
                  AND json_extract(later_user_message.payload_json, '$.idleCompaction') IS NULL
                  AND later_user_message.updated_at
                    > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at))))
      ORDER BY card.updated_at DESC, card.turn_item_id DESC LIMIT 1) AS waiting_card,
    (SELECT coalesce(json_extract(task.value, '$.needsUserActionAt'), t.updated_at)
              || ' task:' || json_extract(task.value, '$.taskId')
              || '@' || coalesce(json_extract(task.value, '$.needsUserActionAt'), '')
      FROM orchestration_v2_projection_provider_threads agent_session,
           json_each(agent_session.payload_json, '$.pendingBackgroundTasks') task
      WHERE agent_session.provider_thread_id = t.active_provider_thread_id
        AND json_extract(task.value, '$.needsUserAction') IS 1
      ORDER BY 1 DESC LIMIT 1) AS user_only_task
  FROM orchestration_v2_projection_threads t
),
thread_status AS (
  SELECT facts.*, active_run.status AS active_run_status,
    CASE WHEN coalesce(active_run.status, '') NOT IN ('preparing', 'starting', 'running')
          AND presented_run.status IN ('cancelled', 'completed', 'failed', 'interrupted', 'waiting')
         THEN facts.user_only_task END AS user_only_task_while_run_rests
  FROM thread_facts facts
  LEFT JOIN orchestration_v2_projection_runs active_run
    ON active_run.run_id = facts.active_run_id
  LEFT JOIN orchestration_v2_projection_runs presented_run
    ON presented_run.run_id = facts.latest_presented_run_id
),
thread_ancestors(thread_id, ancestor_thread_id, levels_up) AS (
  SELECT thread_id, parent_thread_id, 1 FROM thread_facts
  WHERE relationship_to_parent IS 'subagent' OR is_side_chat
  UNION ALL
  SELECT descendant.thread_id, ancestor.parent_thread_id, descendant.levels_up + 1
  FROM thread_ancestors descendant
  JOIN thread_facts ancestor ON ancestor.thread_id = descendant.ancestor_thread_id
  WHERE (ancestor.relationship_to_parent IS 'subagent' OR ancestor.is_side_chat)
    AND descendant.levels_up < 16
),
child_user_requests AS MATERIALIZED (
  SELECT family.ancestor_thread_id, child.thread_id, child.updated_at,
    CASE
      WHEN NOT child.is_t3_subagent THEN child.user_only_task_while_run_rests
      WHEN child.pending_approval IS NULL
        THEN coalesce(child.waiting_card, child.user_only_task_while_run_rests)
      WHEN child.active_run_status IS NOT NULL THEN child.pending_approval
      ELSE child.user_only_task_while_run_rests
    END AS user_request
  FROM thread_ancestors family
  CROSS JOIN thread_status child ON child.thread_id = family.thread_id
  WHERE NOT child.is_deleted_or_archived
    AND (child.is_t3_subagent OR child.is_side_chat)
)
SELECT
  thread.thread_id,
  project.title AS project_title,
  thread.title AS thread_title,
  thread.payload_json AS thread_json,
  agent_session.payload_json AS session_json,
  current_run.run_id,
  current_run.status AS run_status,
  current_run.requested_at,
  current_run.payload_json AS run_json,
  coalesce(
    thread.pending_approval,
    thread.pending_question,
    thread.waiting_card,
    thread.user_only_task_while_run_rests,
    (SELECT child.user_request FROM child_user_requests child
      WHERE child.ancestor_thread_id = thread.thread_id AND child.user_request IS NOT NULL
      ORDER BY child.updated_at DESC, child.thread_id DESC LIMIT 1)
  ) AS asked_at_and_pending_request_id,
  EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items work
    WHERE work.thread_id = thread.thread_id AND work.status IN ('pending', 'running', 'waiting')
      AND (work.type = 'subagent'
        OR (work.type = 'dynamic_tool'
            AND json_extract(work.payload_json, '$.input.persistent') IS NOT 1))
      AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs rolled_back_run
            WHERE rolled_back_run.run_id = work.run_id AND rolled_back_run.status = 'rolled_back')
  ) AS subagent_or_tool_still_working,
  EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items stop_request
    WHERE stop_request.thread_id = thread.thread_id AND stop_request.run_id = current_run.run_id
      AND stop_request.type = 'run_interrupt_request' AND stop_request.status <> 'cancelled'
  ) AS user_requested_stop,
  (json_extract(current_run.payload_json, '$.output') IS NULL
    AND EXISTS (SELECT 1 FROM orchestration_v2_projection_messages scheduled_prompt
      WHERE scheduled_prompt.message_id = json_extract(current_run.payload_json, '$.userMessageId')
        AND json_extract(scheduled_prompt.payload_json, '$.scheduledTaskId') IS NOT NULL)
    AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages reply
      WHERE reply.run_id = current_run.run_id
        AND reply.message_id <> json_extract(current_run.payload_json, '$.userMessageId')
        AND (trim(coalesce(json_extract(reply.payload_json, '$.text'), '')) <> ''
          OR coalesce(json_array_length(reply.payload_json, '$.attachments'), 0) > 0))
    AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items tool_reply
      WHERE tool_reply.run_id = current_run.run_id AND tool_reply.type = 'dynamic_tool'
        AND tool_reply.status = 'completed'
        AND (tool_reply.payload_json LIKE '%sentMessage%'
          OR tool_reply.payload_json LIKE '%htmlRender%'))
  ) AS scheduled_run_said_nothing
FROM thread_status thread
JOIN projection_projects project
  ON project.project_id = thread.project_id
  AND project.deleted_at IS NULL AND project.archived_at IS NULL
LEFT JOIN orchestration_v2_projection_runs current_run
  ON current_run.run_id = coalesce(thread.active_run_id, thread.latest_presented_run_id)
LEFT JOIN orchestration_v2_projection_provider_threads agent_session
  ON agent_session.provider_thread_id = thread.active_provider_thread_id
WHERE NOT thread.is_deleted_or_archived
  AND thread.relationship_to_parent IS NOT 'subagent' AND NOT thread.is_side_chat
  AND json_extract(thread.payload_json, '$.lineage.workflowStep') IS NOT 1
ORDER BY project.created_at, thread.created_at";

const DATABASE_VERSION_QUERY: &str = "SELECT max(migration_id) FROM effect_sql_migrations";

pub struct Reading {
    pub threads: Vec<Thread>,
    pub unknown_names: BTreeSet<String>,
}

pub struct T3Database {
    path: PathBuf,
    environment_id_for_links: Option<String>,
    last_read: Option<LastRead>,
}

struct LastRead {
    latest_commit: Option<CommitMark>,
    reading: Reading,
}

const WAL_INDEX_HEADER_BYTES: usize = 48;
const WAL_INDEX_VERSION: u32 = 3_007_000;

#[derive(Debug, PartialEq, Eq)]
struct CommitMark {
    database_file: (u64, u64, u64, i64, i64),
    wal_index_file: (u64, u64),
    wal_index_header: [u8; WAL_INDEX_HEADER_BYTES],
}

impl CommitMark {
    fn latest_in(database: &Path) -> Option<Self> {
        let file = fs::metadata(database).ok()?;
        let mut wal_index_path = database.as_os_str().to_owned();
        wal_index_path.push("-shm");
        let mut wal_index = File::open(wal_index_path).ok()?;
        let wal_index_file = wal_index.metadata().ok()?;
        let mut header_and_its_copy = [[0; WAL_INDEX_HEADER_BYTES]; 2];
        wal_index
            .read_exact(header_and_its_copy.as_flattened_mut())
            .ok()?;
        let [wal_index_header, copy] = header_and_its_copy;
        let is_whole = wal_index_header == copy;
        let is_known = wal_index_header.starts_with(&WAL_INDEX_VERSION.to_ne_bytes());
        (is_whole && is_known).then(|| Self {
            database_file: (
                file.dev(),
                file.ino(),
                file.size(),
                file.mtime(),
                file.mtime_nsec(),
            ),
            wal_index_file: (wal_index_file.dev(), wal_index_file.ino()),
            wal_index_header,
        })
    }
}

impl T3Database {
    pub fn new() -> Self {
        let t3_data = home().join(".t3/userdata");
        Self {
            environment_id_for_links: fs::read_to_string(t3_data.join("environment-id"))
                .ok()
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty()),
            path: t3_data.join("statev2.sqlite"),
            last_read: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&mut self) -> Result<&Reading> {
        ensure!(
            self.path.exists(),
            "{} does not exist. Is T3 Code installed on this computer, and has it been started once?",
            self.path.display()
        );
        let latest_commit = CommitMark::latest_in(&self.path);
        let still_current = |last_read: &LastRead| {
            latest_commit.is_some() && last_read.latest_commit == latest_commit
        };
        let last_read = match self.last_read.take().filter(still_current) {
            Some(last_read) => last_read,
            None => LastRead {
                reading: self.read_from_disk()?,
                latest_commit,
            },
        };
        Ok(&self.last_read.insert(last_read).reading)
    }

    fn read_from_disk(&self) -> Result<Reading> {
        let connection = open_read_only(&self.path)
            .with_context(|| format!("cannot open {}", self.path.display()))?;
        read_threads(&connection, self.environment_id_for_links.as_deref())
    }

    pub fn version(&self) -> Option<i64> {
        open_read_only(&self.path)
            .ok()?
            .query_row(DATABASE_VERSION_QUERY, [], |row| row.get(0))
            .ok()
    }
}

fn open_read_only(database: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(BUSY_DATABASE_TIMEOUT)?;
    Ok(connection)
}

fn read_threads(
    connection: &Connection,
    environment_id_for_links: Option<&str>,
) -> Result<Reading> {
    let snapshot = connection.unchecked_transaction()?;
    let unknown_names = contract::verify(&snapshot)?;
    let mut threads = Vec::new();
    each_row(&snapshot, "thread", WATCHED_THREADS_QUERY, |row| {
        threads.push(watched_thread(row, environment_id_for_links)?);
        Ok(())
    })?;
    Ok(Reading {
        threads,
        unknown_names,
    })
}

fn watched_thread(row: &Row, environment_id_for_links: Option<&str>) -> Result<Thread> {
    let flag = |column: &str| row.get::<_, bool>(column);
    let thread_id: String = row.get("thread_id")?;
    let stored = contract::stored_thread(row)?;
    let session = contract::stored_session(row)?;
    let mut run = match row.get::<_, Option<String>>("run_id")? {
        Some(_) => Some(contract::stored_run(row)?),
        None => None,
    };

    let last_visited_at = stored.last_visited_at.0.map(|visited| visited.0);
    let last_opened_at = stored.opens.map(|opens| opens.opened_at.0);
    let request: Option<String> = row.get("asked_at_and_pending_request_id")?;
    let pending_user_request = request
        .map(|asked_at_and_id| {
            let (asked_at, id) = asked_at_and_id.split_once(' ').unwrap_or_default();
            anyhow::Ok(UserRequest {
                id: id.to_owned(),
                asked_at: UtcTime::try_from(asked_at.to_owned())?.0,
            })
        })
        .transpose()
        .context("its input request")?;

    let mut awaits_background_work = false;
    if let Some(Run {
        state: RunState::Ended {
            how: how @ RunEnd::Completed,
            ..
        },
        ..
    }) = &mut run
    {
        let mut tasks = session.pending_background_tasks.iter();
        awaits_background_work = tasks.any(|task| task.is_awaited())
            || stored.pull_requests.iter().any(|pr| pr.is_still_awaited())
            || flag("subagent_or_tool_still_working")?;
        if flag("user_requested_stop")? || flag("scheduled_run_said_nothing")? {
            *how = RunEnd::CompletedSilently;
        }
    }

    Ok(Thread {
        link: environment_id_for_links
            .map(|environment_id| thread_link(environment_id, &thread_id)),
        thread_id,
        project: row.get("project_title")?,
        title: row.get("thread_title")?,
        run,
        last_seen_at: last_visited_at.max(last_opened_at),
        pending_user_request,
        awaits_background_work,
    })
}

fn thread_link(environment_id: &str, thread_id: &str) -> String {
    format!(
        "https://app.t3.codes/threads/{}/{}",
        percent_encode(environment_id),
        percent_encode(thread_id)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    const TABLES_AS_T3_CODE_0_1_17_HAS_THEM: &str = "
        CREATE TABLE projection_projects (project_id TEXT, title TEXT, created_at TEXT, deleted_at TEXT, archived_at TEXT);
        CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, project_id TEXT, title TEXT, active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, payload_json TEXT);
        CREATE TABLE orchestration_v2_projection_runs (run_id TEXT, thread_id TEXT, ordinal INTEGER, status TEXT, requested_at TEXT, payload_json TEXT);
        CREATE TABLE orchestration_v2_projection_runtime_requests (runtime_request_id TEXT, thread_id TEXT, kind TEXT, status TEXT, created_at TEXT);
        CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT, thread_id TEXT, run_id TEXT, type TEXT, status TEXT, updated_at TEXT, payload_json TEXT);
        CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT, payload_json TEXT);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT, thread_id TEXT, run_id TEXT, role TEXT, updated_at TEXT, payload_json TEXT);
        INSERT INTO projection_projects VALUES ('p1', 'card', '2026-01-01', NULL, NULL);";

    const RUN_REQUESTED_AT: &str = "2026-01-02T09:59:59.000Z";
    const RUN_STARTED_AT: &str = "2026-01-02T10:00:00.000Z";
    const RUN_ENDED_AT: &str = "2026-01-02T10:00:40.500Z";
    const REQUEST_CREATED_AT: &str = "2026-01-02T10:00:05.000Z";
    const ITEM_UPDATED_AT: &str = "2026-01-02T10:00:10.000Z";
    const BEFORE_THE_ITEM: &str = "2026-01-02T10:00:00.000Z";
    const AFTER_THE_ITEM: &str = "2026-01-02T11:00:00.000Z";

    const EVERY_THREAD_STORES: &str = r#"{"creationSource":"web","lastVisitedAt":null,"lineage":{"parentThreadId":null,"relationshipToParent":null}}"#;
    const EVERY_MESSAGE_STORES: &str = r#"{"createdBy":"user","text":"","attachments":[]}"#;
    const EVERY_ITEM_STORES: &str = r#"{"startedAt":null}"#;

    const NOTHING_SPECIAL: &str = "{}";
    const T3_SUBAGENT_OF_T1: &str = r#"{"creationSource":"mcp","lineage":{"parentThreadId":"t1","relationshipToParent":"subagent"}}"#;
    const SIDE_CHAT_OF_T1: &str =
        r#"{"lineage":{"parentThreadId":"t1","relationshipToParent":"fork","sideChat":true}}"#;

    struct Fixture {
        connection: Connection,
    }

    impl Fixture {
        fn new() -> Self {
            Self::filling(Connection::open_in_memory().unwrap())
        }

        fn filling(connection: Connection) -> Self {
            connection
                .execute_batch(TABLES_AS_T3_CODE_0_1_17_HAS_THEM)
                .unwrap();
            Self { connection }
        }

        fn sql(&self, sql: &str) -> &Self {
            self.connection.execute_batch(sql).unwrap();
            self
        }

        fn insert(&self, table: &str, values: &[&str]) -> &Self {
            let marks = vec!["?"; values.len()].join(", ");
            self.connection
                .execute(
                    &format!("INSERT INTO orchestration_v2_projection_{table} VALUES ({marks})"),
                    rusqlite::params_from_iter(values),
                )
                .unwrap();
            self
        }

        fn thread(&self, id: &str, payload: &str) -> &Self {
            self.connection
                .execute(
                    "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', ?1, 'pt-' || ?1, '2026-01-01', '2026-01-01T00:00:00.000Z', NULL, NULL, json_patch(?2, ?3))",
                    (id, EVERY_THREAD_STORES, payload),
                )
                .unwrap();
            self.insert("provider_threads", &[&format!("pt-{id}"), "{}"])
        }

        fn run(&self, thread: &str, ordinal: i64, status: &str) -> &Self {
            self.run_with(thread, ordinal, status, NOTHING_SPECIAL)
        }

        fn run_with(&self, thread: &str, ordinal: i64, status: &str, payload: &str) -> &Self {
            let id = format!("{thread}:{ordinal}");
            let prompt = format!("prompt-of-{id}");
            self.connection
                .execute(
                    "INSERT INTO orchestration_v2_projection_runs VALUES (?1, ?2, ?3, ?4, ?5,
                       json_patch(json_object('userMessageId', ?6,
                         'startedAt', CASE WHEN ?4 <> 'queued' THEN ?7 END,
                         'completedAt', CASE WHEN ?4 NOT IN ('queued', 'running', 'waiting') THEN ?8 END), ?9))",
                    (&id, thread, ordinal, status, RUN_REQUESTED_AT, &prompt, RUN_STARTED_AT, RUN_ENDED_AT, payload),
                )
                .unwrap();
            self.message(&prompt, thread, &id, BEFORE_THE_ITEM, NOTHING_SPECIAL)
        }

        fn end_every_run(&self, status: &str) -> &Self {
            self.sql(&format!(
                "UPDATE orchestration_v2_projection_runs SET status = '{status}', payload_json = json_set(payload_json, '$.completedAt', '{RUN_ENDED_AT}')"
            ))
        }

        fn change_run(&self, id: &str, change: &str) -> &Self {
            self.sql(&format!(
                "UPDATE orchestration_v2_projection_runs SET {change} WHERE run_id = '{id}'"
            ))
        }

        fn change_prompt_of_run(&self, id: &str, payload: &str) -> &Self {
            self.sql(&format!(
                "UPDATE orchestration_v2_projection_messages SET payload_json = json_patch(payload_json, '{payload}') WHERE message_id = 'prompt-of-{id}'"
            ))
        }

        fn request(&self, thread: &str, id: &str, kind: &str, status: &str) -> &Self {
            self.insert(
                "runtime_requests",
                &[id, thread, kind, status, REQUEST_CREATED_AT],
            )
        }

        fn item_of_run_1(
            &self,
            thread: &str,
            id: &str,
            kind: &str,
            status: &str,
            payload: &str,
        ) -> &Self {
            self.connection
                .execute(
                    "INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, ?2, ?2 || ':1', ?3, ?4, ?5, json_patch(?6, ?7))",
                    (id, thread, kind, status, ITEM_UPDATED_AT, EVERY_ITEM_STORES, payload),
                )
                .unwrap();
            self
        }

        fn background_tasks(&self, thread: &str, tasks: &str) -> &Self {
            self.sql(&format!(
                r#"UPDATE orchestration_v2_projection_provider_threads SET payload_json = '{{"pendingBackgroundTasks":{tasks}}}' WHERE provider_thread_id = 'pt-{thread}'"#
            ))
        }

        fn message(
            &self,
            id: &str,
            thread: &str,
            run: &str,
            updated_at: &str,
            payload: &str,
        ) -> &Self {
            self.connection
                .execute(
                    "INSERT INTO orchestration_v2_projection_messages VALUES (?1, ?2, ?3, 'user', ?4, json_patch(?5, ?6))",
                    (id, thread, run, updated_at, EVERY_MESSAGE_STORES, payload),
                )
                .unwrap();
            self
        }

        fn read(&self) -> Result<Reading> {
            read_threads(&self.connection, Some("env"))
        }

        fn ends_silently(&self) -> bool {
            let state = self.only().run.map(|run| run.state);
            matches!(
                state,
                Some(RunState::Ended {
                    how: RunEnd::CompletedSilently,
                    ..
                })
            )
        }

        fn only(&self) -> Thread {
            let mut watched = self.read().unwrap().threads;
            assert_eq!(watched.len(), 1, "{watched:?}");
            watched.remove(0)
        }

        fn current_run(&self) -> String {
            self.only().run.unwrap().id
        }

        fn asks(&self) -> Option<String> {
            self.only().pending_user_request.map(|request| request.id)
        }

        fn error(&self) -> String {
            format!("{:#}", self.read().err().unwrap())
        }
    }

    fn at(time: &str) -> Timestamp {
        time.parse().unwrap()
    }

    #[test]
    fn reads_a_running_thread() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .run("t1", 2, "running");
        let watched = fixture.read().unwrap().threads;
        assert_eq!(
            watched,
            vec![Thread {
                project: "card".into(),
                thread_id: "t1".into(),
                title: "t1".into(),
                link: Some("https://app.t3.codes/threads/env/t1".into()),
                run: Some(Run {
                    id: "t1:2".into(),
                    state: RunState::Underway,
                    started_at: at(RUN_STARTED_AT),
                }),
                last_seen_at: None,
                pending_user_request: None,
                awaits_background_work: false,
            }]
        );
    }

    #[test]
    fn run_not_yet_started_counts_from_when_it_was_requested() {
        let fixture = Fixture::new();
        fixture.thread("t1", NOTHING_SPECIAL).run("t1", 1, "queued");
        assert_eq!(fixture.only().run.unwrap().started_at, at(RUN_REQUESTED_AT));
    }

    #[test]
    fn thread_was_last_seen_at_the_later_of_its_visit_and_its_opening() {
        let visited_at_10_and_opened_at = |opens: &str| {
            let fixture = Fixture::new();
            let payload = format!(r#"{{"lastVisitedAt":"2026-01-02T10:00:00.250Z"{opens}}}"#);
            fixture.thread("t1", &payload).only().last_seen_at.unwrap()
        };
        let visited_at = at("2026-01-02T10:00:00.250Z");
        assert_eq!(visited_at_10_and_opened_at(""), visited_at);
        assert_eq!(
            visited_at_10_and_opened_at(r#","opens":{"openedAt":1767340000000}"#),
            visited_at
        );
        assert_eq!(
            visited_at_10_and_opened_at(r#","opens":{"openedAt":1967348000000}"#),
            Timestamp::from_millisecond(1967348000000).unwrap()
        );
    }

    #[test]
    fn request_carries_the_time_it_was_asked() {
        let asked_secs_after_the_run_started = |fixture: &Fixture| {
            let asked_at = fixture.only().pending_user_request.unwrap().asked_at;
            asked_at.duration_since(at(RUN_STARTED_AT)).as_secs()
        };
        let question = Fixture::new();
        question
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "waiting")
            .request("t1", "q", "user_input", "pending");
        assert_eq!(asked_secs_after_the_run_started(&question), 5);
        let card = Fixture::new();
        card.thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "running")
            .item_of_run_1("t1", "c", "secret_request", "waiting", "{}");
        assert_eq!(asked_secs_after_the_run_started(&card), 10);
        let task = Fixture::new();
        task.thread("t1", NOTHING_SPECIAL).run("t1", 1, "completed").background_tasks("t1", r#"[{"taskId":"b","kind":"command","needsUserAction":true,"needsUserActionAt":"2026-01-02T10:00:20Z"}]"#);
        assert_eq!(asked_secs_after_the_run_started(&task), 20);
    }

    #[test]
    fn working_run_outranks_a_message_queued_behind_it() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "running")
            .run("t1", 2, "queued");
        assert_eq!(fixture.current_run(), "t1:1");
    }

    #[test]
    fn skips_runs_t3_code_itself_leaves_out() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed");
        let queued_message_being_held = r#"{"queueHeld":true}"#;
        fixture.run_with("t1", 2, "queued", queued_message_being_held);
        let before_it_started = "payload_json = json_set(payload_json, '$.startedAt', NULL)";
        fixture
            .run("t1", 3, "cancelled")
            .change_run("t1:3", before_it_started);
        let idle_compaction_by_t3_code = r#"{"idleCompaction":"beforeCacheExpires"}"#;
        fixture
            .run("t1", 4, "running")
            .change_prompt_of_run("t1:4", idle_compaction_by_t3_code);
        assert_eq!(fixture.current_run(), "t1:1");
    }

    #[test]
    fn failed_compaction_and_started_cancellation_still_count() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .run("t1", 2, "failed")
            .change_prompt_of_run("t1:2", r#"{"idleCompaction":"beforeCacheExpires"}"#);
        assert_eq!(fixture.current_run(), "t1:2");
        fixture.run("t1", 3, "cancelled");
        assert_eq!(fixture.current_run(), "t1:3");
    }

    #[test]
    fn pending_request_asks_and_an_approval_comes_before_a_question() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "waiting");
        assert_eq!(fixture.asks(), None);
        fixture
            .request("t1", "answered", "user_input", "resolved")
            .request("t1", "internal", "auth_refresh", "pending");
        assert_eq!(fixture.asks(), None);
        fixture.request("t1", "question", "user_input", "pending");
        assert_eq!(fixture.asks().as_deref(), Some("question"));
        fixture.request("t1", "approve", "command", "pending");
        assert_eq!(fixture.asks().as_deref(), Some("approve"));
    }

    #[test]
    fn secret_card_asks_only_while_its_run_is_live() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "running")
            .item_of_run_1("t1", "card", "secret_request", "waiting", "{}");
        assert_eq!(fixture.asks().as_deref(), Some("card"));
        fixture.end_every_run("interrupted");
        assert_eq!(fixture.asks(), None);
    }

    #[test]
    fn link_card_asks_until_a_later_run_completes() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .item_of_run_1("t1", "link", "link_request", "waiting", "{}");
        assert_eq!(fixture.asks().as_deref(), Some("link"));
        fixture
            .run("t1", 2, "completed")
            .change_run("t1:2", "requested_at = '2026-01-02T12:00:00.000Z'");
        assert_eq!(fixture.asks(), None);
    }

    #[test]
    fn link_card_asks_until_the_user_writes_again() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .item_of_run_1("t1", "link", "link_request", "waiting", "{}")
            .message(
                "written-before-the-card",
                "t1",
                "t1:1",
                BEFORE_THE_ITEM,
                r#"{"createdBy":"user"}"#,
            )
            .message(
                "written-by-an-agent",
                "t1",
                "t1:1",
                AFTER_THE_ITEM,
                r#"{"createdBy":"agent"}"#,
            )
            .message(
                "sent-by-a-schedule",
                "t1",
                "t1:1",
                AFTER_THE_ITEM,
                r#"{"createdBy":"user","scheduledTaskId":"s"}"#,
            );
        assert_eq!(fixture.asks().as_deref(), Some("link"));
        fixture.message(
            "written-by-the-user-after-the-card",
            "t1",
            "t1:1",
            AFTER_THE_ITEM,
            r#"{"createdBy":"user"}"#,
        );
        assert_eq!(fixture.asks(), None);
    }

    #[test]
    fn background_work_that_needs_the_user_asks_once_the_run_rests() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "running")
            .background_tasks("t1", r#"[{"taskId":"z","kind":"command"},{"taskId":"b","kind":"command","needsUserAction":true,"needsUserActionAt":"2026-01-02T10:00:20Z"}]"#);
        assert_eq!(fixture.asks(), None);
        fixture.end_every_run("completed");
        assert_eq!(
            fixture.asks().as_deref(),
            Some("task:b@2026-01-02T10:00:20Z")
        );
    }

    #[test]
    fn child_approval_or_card_asks_through_the_thread_it_works_for() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .thread("child", T3_SUBAGENT_OF_T1)
            .run("child", 1, "waiting")
            .request("child", "question", "user_input", "pending");
        assert_eq!(fixture.asks(), None);
        fixture.request("child", "approve", "file-change", "pending");
        assert_eq!(fixture.asks().as_deref(), Some("approve"));
        fixture.end_every_run("interrupted");
        assert_eq!(fixture.asks(), None);
        fixture
            .sql("DELETE FROM orchestration_v2_projection_runtime_requests")
            .item_of_run_1("child", "link", "link_request", "waiting", "{}");
        assert_eq!(fixture.asks().as_deref(), Some("link"));
        fixture.sql("UPDATE orchestration_v2_projection_threads SET archived_at = '2026-02-01' WHERE thread_id = 'child'");
        assert_eq!(fixture.asks(), None);
    }

    #[test]
    fn grandchild_asks_through_the_top_thread_but_a_provider_subagent_never_does() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .thread("child", T3_SUBAGENT_OF_T1)
            .thread("grandchild", r#"{"creationSource":"mcp","lineage":{"parentThreadId":"child","relationshipToParent":"subagent"}}"#)
            .run("grandchild", 1, "waiting")
            .request("grandchild", "deep", "permission", "pending")
            .thread("native", r#"{"creationSource":"provider","lineage":{"parentThreadId":"t1","relationshipToParent":"subagent"}}"#)
            .run("native", 1, "waiting")
            .request("native", "inner", "permission", "pending");
        assert_eq!(fixture.asks().as_deref(), Some("deep"));
        fixture.sql("DELETE FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id = 'deep'");
        assert_eq!(fixture.asks(), None);
    }

    #[test]
    fn background_work_of_a_grandchild_asks_through_the_top_thread_once_its_run_rests() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .thread("child", T3_SUBAGENT_OF_T1)
            .thread("grandchild", r#"{"creationSource":"mcp","lineage":{"parentThreadId":"child","relationshipToParent":"subagent"}}"#)
            .run("grandchild", 1, "running")
            .background_tasks(
                "grandchild",
                r#"[{"taskId":"b","kind":"command","needsUserAction":true}]"#,
            );
        assert_eq!(fixture.asks(), None);
        fixture.end_every_run("completed");
        assert_eq!(fixture.asks().as_deref(), Some("task:b@"));
    }

    #[test]
    fn side_chat_asks_only_through_background_work() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .thread("chat", SIDE_CHAT_OF_T1)
            .run("chat", 1, "waiting")
            .request("chat", "approve", "command", "pending");
        assert_eq!(fixture.asks(), None);
        fixture.background_tasks(
            "chat",
            r#"[{"taskId":"b","kind":"command","needsUserAction":true}]"#,
        );
        assert_eq!(fixture.asks().as_deref(), Some("task:b@"));
    }

    #[test]
    fn background_work_holds_a_finished_thread() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed");
        let tasks = |json: &str| {
            let fixture = fixture.background_tasks("t1", json);
            fixture.only().awaits_background_work
        };
        assert!(!tasks("[]"));
        let dev_server_and_monitor =
            r#"[{"taskId":"a","kind":"command"},{"taskId":"b","kind":"monitor"}]"#;
        assert!(!tasks(dev_server_and_monitor));
        assert!(tasks(r#"[{"taskId":"a","kind":"command","awaited":true}]"#));
        assert!(tasks(r#"[{"taskId":"a","kind":"subagent"}]"#));
        assert!(tasks(r#"[{"taskId":"a","kind":"background_task"}]"#));
        fixture.end_every_run("failed");
        let failure_is_held_back = fixture.only().awaits_background_work;
        assert!(!failure_is_held_back);
    }

    #[test]
    fn running_subagent_or_tool_holds_a_finished_thread() {
        let holds = |kind: &str, status: &str, payload: &str| {
            let fixture = Fixture::new();
            fixture
                .thread("t1", NOTHING_SPECIAL)
                .run("t1", 1, "completed")
                .item_of_run_1("t1", "i", kind, status, payload);
            fixture.only().awaits_background_work
        };
        assert!(holds("subagent", "running", "{}"));
        assert!(holds("subagent", "waiting", "{}"));
        assert!(!holds("subagent", "completed", "{}"));
        assert!(holds("dynamic_tool", "running", r#"{"input":{"url":"x"}}"#));
        assert!(holds("dynamic_tool", "pending", r#"{"input":"text"}"#));
        let tool_kept_open_on_purpose = r#"{"input":{"persistent":true}}"#;
        assert!(!holds("dynamic_tool", "running", tool_kept_open_on_purpose));
        assert!(!holds("command_execution", "running", "{}"));

        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "rolled_back")
            .run("t1", 2, "completed")
            .item_of_run_1("t1", "i", "subagent", "running", "{}");
        assert!(!fixture.only().awaits_background_work);
    }

    #[test]
    fn watched_pull_request_holds_while_its_checks_run() {
        let holds = |source: &str, state: &str, watch: &str| {
            let fixture = Fixture::new();
            let payload = format!(
                r#"{{"pullRequests":[{{"source":"{source}","snapshot":{{"state":"{state}"}}{watch}}}]}}"#
            );
            fixture.thread("t1", &payload).run("t1", 1, "completed");
            fixture.only().awaits_background_work
        };
        let checks_run = r#","watch":{"checksPending":true}"#;
        let checks_not_read_yet = r#","watch":{}"#;
        let checks_done = r#","watch":{"checksPending":false}"#;
        let watched_until_merged = r#","watch":{"checksPending":false,"until":"merged"}"#;
        assert!(!holds("agent", "open", ""));
        assert!(holds("agent", "open", checks_run));
        assert!(holds("agent", "open", checks_not_read_yet));
        assert!(!holds("agent", "open", checks_done));
        assert!(holds("agent", "open", watched_until_merged));
        assert!(holds("agent", "merged", checks_done));
        assert!(!holds("stack-dismissed", "open", checks_run));
    }

    #[test]
    fn stopped_run_ends_silently() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed");
        assert!(!fixture.ends_silently());
        fixture.item_of_run_1(
            "t1",
            "stop-the-user-took-back",
            "run_interrupt_request",
            "cancelled",
            "{}",
        );
        assert!(!fixture.ends_silently());
        fixture.item_of_run_1("t1", "stop", "run_interrupt_request", "completed", "{}");
        assert!(fixture.ends_silently());
        fixture.end_every_run("failed");
        let failure_after_a_stop_ends_silently = fixture.ends_silently();
        assert!(!failure_after_a_stop_ends_silently);
    }

    #[test]
    fn scheduled_check_that_said_nothing_ends_silently() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "completed")
            .message(
                "blank",
                "t1",
                "t1:1",
                "2026-01-02T10:00:30.000Z",
                r#"{"text":"  "}"#,
            )
            .item_of_run_1(
                "t1",
                "tool",
                "dynamic_tool",
                "completed",
                r#"{"toolName":"read"}"#,
            );
        let run_the_user_asked_for_ends_silently = fixture.ends_silently();
        assert!(!run_the_user_asked_for_ends_silently);
        fixture.change_prompt_of_run("t1:1", r#"{"scheduledTaskId":"s"}"#);
        assert!(fixture.ends_silently());
        fixture.item_of_run_1(
            "t1",
            "sent",
            "dynamic_tool",
            "completed",
            r#"{"output":{"sentMessage":true}}"#,
        );
        assert!(!fixture.ends_silently());
        fixture
            .sql("DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id = 'sent'")
            .message(
                "reply",
                "t1",
                "t1:1",
                "2026-01-02T10:00:40.000Z",
                r#"{"text":"The build is red."}"#,
            );
        assert!(!fixture.ends_silently());
    }

    #[test]
    fn subagents_side_chats_and_workflow_steps_are_left_out_but_forks_are_not() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", NOTHING_SPECIAL)
            .thread("child", T3_SUBAGENT_OF_T1)
            .thread("chat", SIDE_CHAT_OF_T1)
            .thread("step", r#"{"lineage":{"workflowStep":true}}"#)
            .thread(
                "fork",
                r#"{"lineage":{"parentThreadId":"t1","relationshipToParent":"fork"}}"#,
            );
        let ids: Vec<_> = fixture
            .read()
            .unwrap()
            .threads
            .into_iter()
            .map(|thread| thread.thread_id)
            .collect();
        assert_eq!(ids, ["t1", "fork"]);
    }

    #[test]
    fn deleted_and_archived_threads_and_projects_are_left_out() {
        let fixture = Fixture::new();
        fixture
            .thread("kept", NOTHING_SPECIAL)
            .thread("deleted", NOTHING_SPECIAL)
            .thread("archived", NOTHING_SPECIAL)
            .thread("in-deleted-project", NOTHING_SPECIAL)
            .thread("in-archived-project", NOTHING_SPECIAL)
            .sql(
                "UPDATE orchestration_v2_projection_threads SET deleted_at = '2026-02-01' WHERE thread_id = 'deleted';
                 UPDATE orchestration_v2_projection_threads SET archived_at = '2026-02-01' WHERE thread_id = 'archived';
                 UPDATE orchestration_v2_projection_threads SET project_id = 'gone' WHERE thread_id = 'in-deleted-project';
                 UPDATE orchestration_v2_projection_threads SET project_id = 'shelved' WHERE thread_id = 'in-archived-project';
                 INSERT INTO projection_projects VALUES ('gone', 'gone', '2026-01-02', '2026-02-01', NULL);
                 INSERT INTO projection_projects VALUES ('shelved', 'shelved', '2026-01-02', NULL, '2026-02-01');",
            );
        assert_eq!(fixture.only().thread_id, "kept");
    }

    #[test]
    fn contract_violations_fail_with_a_short_reason() {
        let cases = [
            (
                "ALTER TABLE orchestration_v2_projection_runs RENAME COLUMN status TO state",
                "no such column: run.status",
            ),
            (
                "UPDATE orchestration_v2_projection_threads SET payload_json = json_remove(payload_json, '$.lastVisitedAt')",
                "thread t1: missing field `lastVisitedAt`",
            ),
            (
                r#"UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.opens', json('{"openedAt":1767348000}'))"#,
                "thread t1: `1767348000` is not a time in milliseconds",
            ),
            (
                r#"UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.creationSource', 'phone', '$.lineage.relationshipToParent', 'subagent')"#,
                "thread t1: a subagent has the unknown creation source `phone`",
            ),
            (
                r#"UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.pullRequests', json('[{"source":"bot","snapshot":null,"watch":{}}]'))"#,
                "thread t1: a watched pull request has the unknown source `bot`",
            ),
            (
                "DELETE FROM projection_projects",
                "thread t1: its project is not stored",
            ),
            (
                "DELETE FROM orchestration_v2_projection_provider_threads",
                "thread t1: its agent session is not stored",
            ),
            (
                "DELETE FROM orchestration_v2_projection_messages",
                "run t1:1: the message that started it is not stored",
            ),
            (
                "UPDATE orchestration_v2_projection_messages SET role = 'person'",
                "message prompt-of-t1:1: unknown role `person`",
            ),
            (
                "UPDATE orchestration_v2_projection_turn_items SET status = 'paused'",
                "turn item i: unknown status `paused`",
            ),
            (
                "UPDATE orchestration_v2_projection_runtime_requests SET kind = 'oauth_consent'",
                "request q: unknown kind `oauth_consent`",
            ),
        ];
        for (change, reason) in cases {
            let fixture = Fixture::new();
            fixture
                .thread("t1", NOTHING_SPECIAL)
                .run("t1", 1, "running")
                .item_of_run_1("t1", "i", "file_change", "running", "{}")
                .request("t1", "q", "user_input", "pending");
            assert!(fixture.read().unwrap().unknown_names.is_empty());
            fixture.sql(change);
            assert_eq!(fixture.error(), reason, "{change}");
        }
    }

    #[test]
    fn names_that_come_with_new_features_are_reported_without_a_failure() {
        let fixture = Fixture::new();
        fixture
            .thread("t1", r#"{"creationSource":"desktop"}"#)
            .run("t1", 1, "completed")
            .item_of_run_1("t1", "i", "voice_note", "completed", "{}")
            .background_tasks("t1", r#"[{"taskId":"a","kind":"tunnel"}]"#);
        let unknown_names: Vec<_> = fixture.read().unwrap().unknown_names.into_iter().collect();
        assert_eq!(
            unknown_names,
            [
                "background task kind `tunnel`",
                "turn item type `voice_note`"
            ]
        );
    }

    #[test]
    fn deleted_thread_that_t3_code_is_emptying_does_not_fail_the_read() {
        let fixture = Fixture::new();
        fixture
            .thread("kept", NOTHING_SPECIAL)
            .thread("deleted", NOTHING_SPECIAL)
            .run("deleted", 1, "completed")
            .sql(
                "UPDATE orchestration_v2_projection_threads SET deleted_at = '2026-02-01', payload_json = '{}' WHERE thread_id = 'deleted';
                 DELETE FROM orchestration_v2_projection_messages",
            );
        assert_eq!(fixture.only().thread_id, "kept");
    }

    struct DatabaseFile {
        dir: PathBuf,
        written_by_t3_code: Fixture,
        read_by_us: T3Database,
    }

    impl DatabaseFile {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("beller-{test}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("statev2.sqlite");
            let connection = Connection::open(&path).unwrap();
            connection
                .pragma_update(None, "journal_mode", "wal")
                .unwrap();
            Self {
                dir,
                written_by_t3_code: Fixture::filling(connection),
                read_by_us: T3Database {
                    path,
                    environment_id_for_links: None,
                    last_read: None,
                },
            }
        }

        fn threads(&mut self) -> usize {
            self.read_by_us.read().unwrap().threads.len()
        }

        fn is_read_again(&mut self) -> bool {
            let threads = self.threads();
            assert_ne!(threads, 0);
            let last_read = self.read_by_us.last_read.as_mut().unwrap();
            last_read.reading.threads.clear();
            self.threads() == threads
        }
    }

    impl Drop for DatabaseFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn database_is_read_again_only_after_a_commit() {
        let mut file = DatabaseFile::new("commits");
        file.written_by_t3_code.thread("t1", NOTHING_SPECIAL);
        assert!(!file.is_read_again());

        file.written_by_t3_code.thread("t2", NOTHING_SPECIAL);
        assert_eq!(file.threads(), 2);
        let empties_the_wal = "PRAGMA wal_checkpoint(TRUNCATE)";
        file.written_by_t3_code
            .connection
            .query_row(empties_the_wal, [], |_| Ok(()))
            .unwrap();
        file.written_by_t3_code.thread("t3", NOTHING_SPECIAL);
        assert_eq!(file.threads(), 3);
    }

    #[test]
    fn database_without_a_wal_is_read_every_time() {
        let mut file = DatabaseFile::new("no-wal");
        file.written_by_t3_code.thread("t1", NOTHING_SPECIAL);
        file.written_by_t3_code
            .connection
            .pragma_update(None, "journal_mode", "delete")
            .unwrap();
        assert!(file.is_read_again());
    }

    #[test]
    fn failed_read_is_tried_again_without_a_commit() {
        let mut file = DatabaseFile::new("failure");
        file.written_by_t3_code
            .thread("t1", NOTHING_SPECIAL)
            .run("t1", 1, "a new status");
        for _ in 0..2 {
            assert!(file.read_by_us.read().is_err());
        }
    }
}
