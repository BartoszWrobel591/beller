use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use rusqlite::{Connection, Row};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};

use crate::engine::{Run, RunEnd, RunState};

const STORED_THREADS_QUERY: &str = "
SELECT thread.thread_id, thread.payload_json AS thread_json, thread.project_id,
  project.project_id IS NOT NULL AS project_is_stored,
  thread.active_provider_thread_id AS session_id, agent_session.payload_json AS session_json
FROM orchestration_v2_projection_threads thread
LEFT JOIN projection_projects project ON project.project_id = thread.project_id
LEFT JOIN orchestration_v2_projection_provider_threads agent_session
  ON agent_session.provider_thread_id = thread.active_provider_thread_id
WHERE thread.deleted_at IS NULL";

const NEWEST_RUNS_QUERY: &str = "
SELECT run.run_id, run.status AS run_status, run.requested_at, run.payload_json AS run_json,
  EXISTS (SELECT 1 FROM orchestration_v2_projection_messages prompt
    WHERE prompt.message_id = json_extract(run.payload_json, '$.userMessageId')) AS prompt_is_stored
FROM orchestration_v2_projection_runs run
JOIN orchestration_v2_projection_threads thread
  ON thread.thread_id = run.thread_id AND thread.deleted_at IS NULL
WHERE run.rowid > (SELECT max(rowid) - 500 FROM orchestration_v2_projection_runs)";

const NEWEST_MESSAGES_QUERY: &str = "
SELECT message.message_id, message.role, message.updated_at, message.payload_json
FROM orchestration_v2_projection_messages message
JOIN orchestration_v2_projection_threads thread
  ON thread.thread_id = message.thread_id AND thread.deleted_at IS NULL
WHERE message.rowid > (SELECT max(rowid) - 200 FROM orchestration_v2_projection_messages)";

const NEWEST_TURN_ITEMS_QUERY: &str = "
SELECT item.turn_item_id, item.type, item.status, item.updated_at, item.payload_json
FROM orchestration_v2_projection_turn_items item
JOIN orchestration_v2_projection_threads thread
  ON thread.thread_id = item.thread_id AND thread.deleted_at IS NULL
WHERE item.rowid > (SELECT max(rowid) - 200 FROM orchestration_v2_projection_turn_items)";

const PENDING_AND_NEWEST_REQUESTS_QUERY: &str = "
SELECT runtime_request_id, status, kind FROM orchestration_v2_projection_runtime_requests
WHERE status = 'pending'
  OR rowid > (SELECT max(rowid) - 500 FROM orchestration_v2_projection_runtime_requests)";

const KNOWN_TURN_ITEM_TYPES: [&str; 27] = [
    "approval_request",
    "assistant_message",
    "checkpoint",
    "command_execution",
    "compaction",
    "dynamic_tool",
    "error",
    "feedback_request",
    "file_change",
    "file_search",
    "fork",
    "handoff",
    "handoff_request",
    "link_request",
    "notification",
    "proposed_plan",
    "reasoning",
    "run_interrupt_request",
    "run_interrupt_result",
    "secret_request",
    "subagent",
    "system_notice",
    "thread_created",
    "todo_list",
    "user_input_request",
    "user_message",
    "web_search",
];

const KNOWN_TURN_ITEM_STATUSES: [&str; 8] = [
    "idle",
    "pending",
    "running",
    "waiting",
    "completed",
    "failed",
    "cancelled",
    "interrupted",
];

const KNOWN_MESSAGE_ROLES: [&str; 3] = ["user", "assistant", "system"];

const KNOWN_REQUEST_STATUSES: [&str; 4] = ["pending", "resolved", "expired", "cancelled"];

const KNOWN_REQUEST_KINDS: [&str; 8] = [
    "user_input",
    "mcp-elicitation",
    "command",
    "file-read",
    "file-change",
    "permission",
    "dynamic_tool_call",
    "auth_refresh",
];

const OLDEST_BELIEVABLE_OPENING_IN_MILLISECONDS: f64 = 1_577_836_800_000.0;

#[derive(Deserialize)]
pub struct Nullable<T>(pub Option<T>);

#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
pub struct UtcTime(pub Timestamp);

impl TryFrom<String> for UtcTime {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        let time = text.parse().ok().filter(|_| text.ends_with('Z'));
        time.map(Self)
            .with_context(|| format!("unreadable time `{text}`"))
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "f64")]
pub struct MillisecondTime(pub Timestamp);

impl TryFrom<f64> for MillisecondTime {
    type Error = anyhow::Error;

    fn try_from(milliseconds: f64) -> Result<Self> {
        let time = Timestamp::from_millisecond(milliseconds as i64).ok();
        time.filter(|_| milliseconds >= OLDEST_BELIEVABLE_OPENING_IN_MILLISECONDS)
            .map(Self)
            .with_context(|| format!("`{milliseconds}` is not a time in milliseconds"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredThread {
    creation_source: CreationSource,
    pub last_visited_at: Nullable<UtcTime>,
    pub opens: Option<Opens>,
    lineage: Lineage,
    #[serde(default)]
    pub pull_requests: Vec<PullRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CreationSource {
    Web,
    Mobile,
    Mcp,
    Provider,
    Server,
    #[serde(untagged)]
    Unknown(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Opens {
    pub opened_at: MillisecondTime,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "the queries use these; parsing checks them")]
struct Lineage {
    parent_thread_id: Nullable<String>,
    relationship_to_parent: Nullable<Relationship>,
    side_chat: Option<bool>,
    workflow_step: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Relationship {
    Fork,
    Subagent,
}

#[derive(Deserialize)]
pub struct PullRequest {
    source: PullRequestSource,
    snapshot: Nullable<PullRequestSnapshot>,
    watch: Option<PullRequestWatch>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum PullRequestSource {
    Manual,
    Created,
    Agent,
    Stack,
    StackDismissed,
    #[serde(untagged)]
    Unknown(String),
}

#[derive(Deserialize)]
struct PullRequestSnapshot {
    state: PullRequestState,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestWatch {
    checks_pending: Option<bool>,
    until: Option<WatchedUntil>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WatchedUntil {
    Merged,
}

impl PullRequest {
    pub fn is_still_awaited(&self) -> bool {
        let Some(watch) = &self.watch else {
            return false;
        };
        let was_merged = matches!(
            self.snapshot.0,
            Some(PullRequestSnapshot {
                state: PullRequestState::Merged
            })
        );
        !matches!(self.source, PullRequestSource::StackDismissed)
            && (watch.checks_pending != Some(false) || watch.until.is_some() || was_merged)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSession {
    #[serde(default)]
    pub pending_background_tasks: Vec<BackgroundTask>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "the queries use these; parsing checks them")]
pub struct BackgroundTask {
    task_id: String,
    kind: BackgroundTaskKind,
    awaited: Option<bool>,
    needs_user_action: Option<bool>,
    needs_user_action_at: Option<UtcTime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackgroundTaskKind {
    Subagent,
    BackgroundTask,
    Command,
    Monitor,
    #[serde(untagged)]
    Unknown(String),
}

impl BackgroundTask {
    pub fn is_awaited(&self) -> bool {
        self.awaited == Some(true)
            || matches!(
                self.kind,
                BackgroundTaskKind::Subagent | BackgroundTaskKind::BackgroundTask
            )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "the queries use these; parsing checks them")]
struct StoredRun {
    user_message_id: String,
    started_at: Nullable<UtcTime>,
    completed_at: Nullable<UtcTime>,
    queue_held: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "the queries use these; parsing checks them")]
struct StoredMessage {
    created_by: Author,
    text: String,
    attachments: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Author {
    User,
    Agent,
    System,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(dead_code, reason = "the queries use these; parsing checks them")]
struct StoredTurnItem {
    started_at: Nullable<UtcTime>,
}

fn parsed<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|error| {
        let text = error.to_string();
        let reason = text.rsplit_once(" at line ").map(|(reason, _)| reason);
        anyhow!("{}", reason.unwrap_or(&text))
    })
}

fn verify_known(row: &Row, column: &str, known_names: &[&str]) -> Result<()> {
    let name = text(row, column)?;
    if !known_names.contains(&name.as_str()) {
        bail!("unknown {column} `{name}`");
    }
    Ok(())
}

fn text(row: &Row, column: &str) -> Result<String> {
    Ok(row.get(column)?)
}

pub fn stored_thread(row: &Row) -> Result<StoredThread> {
    parsed(&text(row, "thread_json")?)
}

pub fn stored_session(row: &Row) -> Result<StoredSession> {
    let Some(json) = row.get::<_, Option<String>>("session_json")? else {
        return Ok(StoredSession::default());
    };
    parsed(&json).context("its agent session")
}

pub fn stored_run(row: &Row) -> Result<Run> {
    let stored: StoredRun = parsed(&text(row, "run_json")?)?;
    let requested_at = UtcTime::try_from(text(row, "requested_at")?)?;
    let how_it_ended = match text(row, "run_status")?.as_str() {
        "preparing" | "queued" | "starting" | "running" | "waiting" => None,
        "completed" => Some(RunEnd::Completed),
        "failed" => Some(RunEnd::Failed),
        "interrupted" | "cancelled" | "rolled_back" => Some(RunEnd::StoppedByTheUser),
        unknown => bail!("unknown status `{unknown}`"),
    };
    let state = match how_it_ended {
        None => RunState::Underway,
        Some(how) => RunState::Ended {
            how,
            at: stored.completed_at.0.context("it ended without a time")?.0,
        },
    };
    Ok(Run {
        id: text(row, "run_id")?,
        state,
        started_at: stored.started_at.0.unwrap_or(requested_at).0,
    })
}

pub fn each_row(
    connection: &Connection,
    kind_of_row: &str,
    query: &str,
    mut use_row: impl FnMut(&Row) -> Result<()>,
) -> Result<()> {
    let mut statement = connection
        .prepare(query)
        .map_err(sqlite_message_without_the_query)?;
    let mut rows = statement
        .query([])
        .map_err(sqlite_message_without_the_query)?;
    while let Some(row) = rows.next().map_err(sqlite_message_without_the_query)? {
        use_row(row).with_context(|| {
            let id = row.get(0).unwrap_or_else(|_| "without an id".to_owned());
            format!("{kind_of_row} {id}")
        })?;
    }
    Ok(())
}

fn sqlite_message_without_the_query(error: rusqlite::Error) -> anyhow::Error {
    match error {
        rusqlite::Error::SqlInputError { msg, .. }
        | rusqlite::Error::SqliteFailure(_, Some(msg)) => anyhow!("{msg}"),
        other => other.into(),
    }
}

pub fn verify(connection: &Connection) -> Result<BTreeSet<String>> {
    let mut unknown_names = BTreeSet::new();
    each_row(connection, "thread", STORED_THREADS_QUERY, |row| {
        verify_thread(row, &mut unknown_names)
    })?;
    each_row(connection, "run", NEWEST_RUNS_QUERY, |row| {
        stored_run(row)?;
        if !row.get::<_, bool>("prompt_is_stored")? {
            bail!("the message that started it is not stored");
        }
        Ok(())
    })?;
    each_row(connection, "message", NEWEST_MESSAGES_QUERY, verify_message)?;
    each_row(connection, "turn item", NEWEST_TURN_ITEMS_QUERY, |row| {
        verify_turn_item(row, &mut unknown_names)
    })?;
    each_row(
        connection,
        "request",
        PENDING_AND_NEWEST_REQUESTS_QUERY,
        verify_request,
    )?;
    Ok(unknown_names)
}

fn verify_thread(row: &Row, unknown_names: &mut BTreeSet<String>) -> Result<()> {
    let thread = stored_thread(row)?;
    let is_subagent = matches!(
        thread.lineage.relationship_to_parent.0,
        Some(Relationship::Subagent)
    );
    if is_subagent && let CreationSource::Unknown(source) = &thread.creation_source {
        bail!("a subagent has the unknown creation source `{source}`");
    }
    for pull_request in &thread.pull_requests {
        if pull_request.watch.is_some()
            && let PullRequestSource::Unknown(source) = &pull_request.source
        {
            bail!("a watched pull request has the unknown source `{source}`");
        }
    }
    if !row.get::<_, bool>("project_is_stored")? {
        bail!("its project is not stored");
    }
    if row.get::<_, Option<String>>("session_id")?.is_some()
        && row.get::<_, Option<String>>("session_json")?.is_none()
    {
        bail!("its agent session is not stored");
    }
    for task in stored_session(row)?.pending_background_tasks {
        if let BackgroundTaskKind::Unknown(kind) = task.kind {
            unknown_names.insert(format!("background task kind `{kind}`"));
        }
    }
    Ok(())
}

fn verify_message(row: &Row) -> Result<()> {
    parsed::<StoredMessage>(&text(row, "payload_json")?)?;
    verify_known(row, "role", &KNOWN_MESSAGE_ROLES)?;
    UtcTime::try_from(text(row, "updated_at")?)?;
    Ok(())
}

fn verify_turn_item(row: &Row, unknown_names: &mut BTreeSet<String>) -> Result<()> {
    parsed::<StoredTurnItem>(&text(row, "payload_json")?)?;
    verify_known(row, "status", &KNOWN_TURN_ITEM_STATUSES)?;
    UtcTime::try_from(text(row, "updated_at")?)?;
    let item_type = text(row, "type")?;
    if !KNOWN_TURN_ITEM_TYPES.contains(&item_type.as_str()) {
        unknown_names.insert(format!("turn item type `{item_type}`"));
    }
    Ok(())
}

fn verify_request(row: &Row) -> Result<()> {
    verify_known(row, "status", &KNOWN_REQUEST_STATUSES)?;
    if text(row, "status")? == "pending" {
        verify_known(row, "kind", &KNOWN_REQUEST_KINDS)?;
    }
    Ok(())
}
