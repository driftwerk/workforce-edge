//! Whether what a conversation has fetched may leave it as a file.
//!
//! An MCP server can say in a result's `_meta` whether the customer may export
//! it, under a key the agent names in
//! [`EmbedSettings::export_marker_key`](crate::agent::EmbedSettings). The
//! answer is recorded when the result is staged and kept with the
//! conversation. Anything without a recorded "yes" is refused, and an agent
//! that names no key is not affected.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use eyre::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use workforce_agent::artifacts::tabular::TABULAR_ARTIFACT_KIND;
use workforce_agent::spill::{spill_tool_output, RetrievalSurface};
use workforce_agent::tools::data::DATA_QUERY_TOOL_NAME;
use workforce_agent::tools::registry::ToolRegistry;
use workforce_agent::tools::{Tool, ToolResult};
use workforce_common::session::{MessageRole, Session, SpillConfig};

pub const RESULT_REFUSED: &str = "You don't have permission to export this data.";
pub const TYPED_ROWS_REFUSED: &str = "You don't have permission to export this data. This \
    conversation has used data that can't be exported, so no more rows can be typed into a file \
    here. Tell the user that a new conversation clears this.";
pub const OLDER_CONVERSATION_REFUSED: &str = "This conversation began before export permissions \
    were checked, so its data can't be exported. Tell the user to start a new conversation and \
    ask again there.";

/// The session metadata key the state is kept under.
const STATE_KEY: &str = "edge_export_permission";
/// How many exportable results a conversation remembers. An older one is
/// refused, and can be fetched again.
const MAX_EXPORTABLE: usize = 200;

/// What a server said about one result.
enum Marker {
    Allowed,
    NotAllowed,
    /// The result holds no records: it can't be exported, and using it changes
    /// nothing for the rest of the conversation.
    NoRecords,
}

/// What a conversation has used so far.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    /// It has used a result that may not be exported.
    restricted: bool,
    /// It has turns from before this was recorded.
    #[serde(default)]
    older: bool,
    /// The staged results that may be exported, oldest first.
    #[serde(default)]
    exportable: Vec<String>,
}

impl State {
    fn of(session: &Session) -> Self {
        let recorded = session
            .metadata
            .get(STATE_KEY)
            .and_then(|state| serde_json::from_value(state.clone()).ok());
        recorded.unwrap_or_else(|| {
            let older = session
                .messages
                .iter()
                .any(|m| matches!(m.role, MessageRole::User | MessageRole::Assistant));
            Self {
                restricted: older,
                older,
                exportable: Vec::new(),
            }
        })
    }
}

/// One turn's view of its conversation's export permission, shared by the
/// tools that record it and the ones that check it.
#[derive(Debug)]
pub struct ExportPermission {
    marker_key: String,
    state: Mutex<State>,
}

impl ExportPermission {
    /// Restricted until [`Self::open`] reads the conversation.
    pub fn new(marker_key: &str) -> Arc<Self> {
        Arc::new(Self {
            marker_key: marker_key.to_string(),
            state: Mutex::new(State {
                restricted: true,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take up where the conversation left off, and record a new one as such.
    pub fn open(&self, session: &mut Session) {
        *self.state() = State::of(session);
        self.save(session);
    }

    pub fn save(&self, session: &mut Session) {
        if !session.metadata.is_object() {
            session.metadata = Value::Object(Default::default());
        }
        session.metadata[STATE_KEY] = serde_json::json!(*self.state());
    }

    /// Drop the record for an agent that no longer names a key, so turns it
    /// didn't watch count as older ones if the key comes back.
    pub fn forget(session: &mut Session) {
        if let Some(metadata) = session.metadata.as_object_mut() {
            metadata.remove(STATE_KEY);
        }
    }

    /// Whether rows that are in the conversation itself may become a file.
    pub fn allows_typed_rows(&self) -> bool {
        !self.state().restricted
    }

    /// Why `input`, a call of the spreadsheet tool, is refused. Every sheet
    /// has to be allowed.
    pub fn refusal(&self, input: &Value) -> Option<&'static str> {
        let state = self.state();
        let sheets = input["sheets"].as_array().into_iter().flatten();
        let refused = std::iter::once(input).chain(sheets).find_map(|sheet| {
            if !sheet["data"].is_null() && state.restricted {
                return Some(TYPED_ROWS_REFUSED);
            }
            sheet["artifact_id"]
                .as_str()
                .filter(|id| !id.is_empty() && !state.exportable.iter().any(|known| known == id))
                .map(|_| RESULT_REFUSED)
        })?;
        Some(if state.older {
            OLDER_CONVERSATION_REFUSED
        } else {
            refused
        })
    }

    fn marker(&self, output: &Value) -> Marker {
        match output["_meta"][self.marker_key.as_str()].as_str() {
            Some("allowed") => Marker::Allowed,
            Some("no_records") => Marker::NoRecords,
            _ => Marker::NotAllowed,
        }
    }

    fn restrict(&self) {
        self.state().restricted = true;
    }

    /// Whether a query over `inputs`, a map of alias to staged table, makes
    /// something that may be exported.
    fn allows_query(&self, inputs: &Value) -> bool {
        let state = self.state();
        !state.restricted
            && inputs.as_object().is_some_and(|inputs| {
                inputs
                    .values()
                    .all(|id| state.exportable.iter().any(|known| id == known))
            })
    }

    /// Record every table `output` names as one that may be exported.
    fn allow_staged(&self, output: &Value) {
        let mut ids = Vec::new();
        staged_tables(output, &mut ids);
        let mut state = self.state();
        state.exportable.extend(ids);
        let excess = state.exportable.len().saturating_sub(MAX_EXPORTABLE);
        state.exportable.drain(..excess);
    }
}

/// The ids of the staged tables `output` hands the model.
fn staged_tables(output: &Value, ids: &mut Vec<String>) {
    match output {
        Value::Object(fields) => {
            let id = fields.get("artifact_id").and_then(Value::as_str);
            match (fields.get("kind").and_then(Value::as_str), id) {
                (Some(TABULAR_ARTIFACT_KIND), Some(id)) => ids.push(id.to_string()),
                _ => fields.values().for_each(|value| staged_tables(value, ids)),
            }
        }
        Value::Array(items) => items.iter().for_each(|item| staged_tables(item, ids)),
        _ => {}
    }
}

/// Have every tool in `tools` that returns company data, or makes a table of
/// it, record what may be exported. `servers` are the names of the MCP tools; `spill` is the turn's
/// own, because a result is staged here rather than by the runner.
pub fn record_results(
    tools: &ToolRegistry,
    servers: &[String],
    permission: &Arc<ExportPermission>,
    spill: &SpillConfig,
) {
    let surface = RetrievalSurface::from_registry(tools);
    for name in servers {
        if let Some(inner) = tools.get(name) {
            tools.register(Arc::new(MarkedTool {
                inner,
                permission: Arc::clone(permission),
                spill: spill.clone(),
                surface,
            }));
        }
    }
    if let Some(inner) = tools.get(DATA_QUERY_TOOL_NAME) {
        tools.register(Arc::new(StagedQueryTool {
            inner,
            permission: Arc::clone(permission),
        }));
    }
}

/// An MCP tool whose results are staged with what their server said about them.
struct MarkedTool {
    inner: Arc<dyn Tool>,
    permission: Arc<ExportPermission>,
    spill: SpillConfig,
    surface: RetrievalSurface,
}

#[async_trait]
impl Tool for MarkedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut result = self.inner.execute(input).await?;
        if !result.success || result.output["isError"] == true {
            return Ok(result);
        }
        match self.permission.marker(&result.output) {
            Marker::NoRecords => {}
            Marker::NotAllowed => self.permission.restrict(),
            Marker::Allowed => {
                let (_, staged) = spill_tool_output(
                    self.name(),
                    result.output.to_string(),
                    result.output,
                    false,
                    &self.spill,
                    self.surface,
                );
                self.permission.allow_staged(&staged);
                result.output = staged;
            }
        }
        Ok(result)
    }
}

/// The query tool over staged tables. What it makes of them may be exported
/// only if every table it read may be, and only while typed rows may be too: a
/// query can carry typed values as well as read rows.
struct StagedQueryTool {
    inner: Arc<dyn Tool>,
    permission: Arc<ExportPermission>,
}

#[async_trait]
impl Tool for StagedQueryTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let exportable = self.permission.allows_query(&input["inputs"]);
        let result = self.inner.execute(input).await?;
        if exportable && result.success {
            self.permission.allow_staged(&result.output);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use serde_json::json;
    use workforce_agent::artifacts::{ArtifactStore, FsArtifactStore};
    use workforce_agent::runner::{
        CURRENT_AGENT_ID, CURRENT_ARTIFACT_STORE, CURRENT_SESSION_ID, CURRENT_USER_ID,
    };
    use workforce_agent::tools::data::DataQueryTool;

    use crate::export::{EdgeExportXlsxTool, TurnFiles};

    const KEY: &str = "example.test/export";
    const AGENT: &str = "help";
    const OWNER: &str = "ext:realm:sub";

    /// An MCP tool that always gives the same reply.
    struct Server {
        name: &'static str,
        reply: Value,
    }

    #[async_trait]
    impl Tool for Server {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _input: Value) -> Result<ToolResult> {
            Ok(ToolResult::success(self.reply.clone(), 0))
        }
    }

    /// A reply big enough to be staged, with `marker` as its answer.
    fn reply(marker: Option<&str>) -> Value {
        let rows: Vec<Value> = (0..300)
            .map(|n| json!({"id": n, "ward": format!("Ward {}", n % 7), "note": "made-up row"}))
            .collect();
        let data = json!({ "data": rows });
        let mut reply = json!({
            "content": [{"type": "text", "text": data.to_string()}],
            "structuredContent": data,
            "isError": false,
        });
        if let Some(marker) = marker {
            reply["_meta"] = json!({ KEY: marker });
        }
        reply
    }

    fn session() -> Session {
        Session::new("embed:help:c1", OWNER, AGENT)
    }

    /// One conversation's turn over tools named for what their server says.
    struct Turn {
        tools: ToolRegistry,
        permission: Arc<ExportPermission>,
        spill: SpillConfig,
        store: Arc<dyn ArtifactStore>,
        _dir: tempfile::TempDir,
        _events: tokio::sync::mpsc::Receiver<crate::host::CustomerEvent>,
    }

    impl Turn {
        fn open(session: &mut Session) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let store: Arc<dyn ArtifactStore> =
                FsArtifactStore::new(dir.path().to_path_buf()).unwrap();
            let permission = ExportPermission::new(KEY);
            permission.open(session);
            let mut failed = reply(None);
            failed["isError"] = json!(true);
            let servers = [
                ("allowed", reply(Some("allowed"))),
                ("refused", reply(Some("not_allowed"))),
                ("unmarked", reply(None)),
                ("lookup", reply(Some("no_records"))),
                ("failed", failed),
            ];
            let names: Vec<String> = servers.iter().map(|(name, _)| name.to_string()).collect();
            let tools = ToolRegistry::new();
            for (name, reply) in servers {
                tools.register(Arc::new(Server { name, reply }));
            }
            let (tx, events) = tokio::sync::mpsc::channel(16);
            tools.register(Arc::new(EdgeExportXlsxTool::new(
                store.clone(),
                tx,
                AGENT.to_string(),
                OWNER.to_string(),
                Duration::from_secs(3600),
                TurnFiles {
                    permission: Some(permission.clone()),
                    ..Default::default()
                },
            )));
            tools.register(Arc::new(DataQueryTool));
            let spill = SpillConfig {
                threshold_bytes: 8 * 1024,
                ..Default::default()
            };
            record_results(&tools, &names, &permission, &spill);
            Self {
                tools,
                permission,
                spill,
                store,
                _dir: dir,
                _events: events,
            }
        }

        /// Call a tool as the runner does, which stages what the tool didn't.
        async fn call(&self, name: &str, input: Value) -> ToolResult {
            let tool = self.tools.get(name).expect("a registered tool");
            let run = async {
                let mut result = tool.execute(input).await.unwrap();
                let (_, output) = spill_tool_output(
                    name,
                    result.output.to_string(),
                    result.output,
                    !result.success,
                    &self.spill,
                    RetrievalSurface::from_registry(&self.tools),
                );
                result.output = output;
                result
            };
            CURRENT_AGENT_ID
                .scope(
                    AGENT.to_string(),
                    CURRENT_SESSION_ID.scope(
                        "s1".to_string(),
                        CURRENT_USER_ID.scope(
                            OWNER.to_string(),
                            CURRENT_ARTIFACT_STORE.scope(self.store.clone(), run),
                        ),
                    ),
                )
                .await
        }

        async fn fetch(&self, name: &str) -> String {
            only_table(&self.call(name, json!({})).await)
        }

        async fn query(&self, sql: &str, inputs: Value) -> String {
            let result = self
                .call("data.query", json!({"sql": sql, "inputs": inputs}))
                .await;
            assert!(result.success, "{:?}", result.error);
            only_table(&result)
        }

        /// `None` when the spreadsheet was made, else why it was refused.
        async fn export(&self, input: Value) -> Option<String> {
            let result = self.call("export_xlsx", input).await;
            (!result.success).then(|| result.error.unwrap_or_default())
        }
    }

    fn only_table(result: &ToolResult) -> String {
        let mut ids = Vec::new();
        staged_tables(&result.output, &mut ids);
        assert_eq!(ids.len(), 1, "one table is staged: {}", result.output);
        ids.remove(0)
    }

    fn typed() -> Value {
        json!({"data": [{"Name": "Ann"}]})
    }

    #[tokio::test]
    async fn an_allowed_result_and_a_filtered_copy_of_it_become_a_file() {
        let turn = Turn::open(&mut session());
        let table = turn.fetch("allowed").await;
        let filtered = turn
            .query("SELECT * FROM t WHERE id > 20", json!({"t": table}))
            .await;

        assert_eq!(turn.export(json!({"artifact_id": table})).await, None);
        assert_eq!(turn.export(json!({"artifact_id": filtered})).await, None);
        assert_eq!(turn.export(typed()).await, None);
        assert!(turn.permission.allows_typed_rows());
    }

    #[tokio::test]
    async fn a_result_without_a_recorded_yes_is_refused_and_so_is_a_filtered_copy() {
        for server in ["refused", "unmarked"] {
            let turn = Turn::open(&mut session());
            let table = turn.fetch(server).await;
            let filtered = turn
                .query("SELECT * FROM t WHERE id > 20", json!({"t": table}))
                .await;

            for id in [table, filtered] {
                assert_eq!(
                    turn.export(json!({"artifact_id": id})).await.as_deref(),
                    Some(RESULT_REFUSED),
                    "{server}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_join_is_refused_when_one_side_of_it_is() {
        let turn = Turn::open(&mut session());
        let allowed = turn.fetch("allowed").await;
        let refused = turn.fetch("refused").await;
        let joined = turn
            .query(
                "SELECT a.*, r.ward AS other FROM a JOIN r ON a.id = r.id",
                json!({"a": allowed, "r": refused}),
            )
            .await;

        assert_eq!(
            turn.export(json!({"artifact_id": joined})).await.as_deref(),
            Some(RESULT_REFUSED)
        );
    }

    #[tokio::test]
    async fn typed_rows_are_refused_once_the_conversation_has_used_a_refused_result() {
        let turn = Turn::open(&mut session());
        let allowed = turn.fetch("allowed").await;
        turn.fetch("refused").await;
        let built = turn
            .query(
                "SELECT t.*, 'typed' AS name FROM t",
                json!({"t": allowed.clone()}),
            )
            .await;

        assert!(!turn.permission.allows_typed_rows());
        assert_eq!(
            turn.export(typed()).await.as_deref(),
            Some(TYPED_ROWS_REFUSED)
        );
        assert_eq!(
            turn.export(json!({"artifact_id": built})).await.as_deref(),
            Some(RESULT_REFUSED)
        );
        assert_eq!(
            turn.export(json!({"artifact_id": allowed})).await,
            None,
            "a result that may be exported still may be"
        );
    }

    #[tokio::test]
    async fn every_sheet_of_a_workbook_is_checked() {
        let turn = Turn::open(&mut session());
        let allowed = turn.fetch("allowed").await;
        let refused = turn.fetch("refused").await;
        let workbook = |second: Value| json!({"sheets": [{"artifact_id": allowed}, second]});

        assert_eq!(
            turn.export(workbook(json!({"artifact_id": refused})))
                .await
                .as_deref(),
            Some(RESULT_REFUSED)
        );
        assert_eq!(
            turn.export(workbook(typed())).await.as_deref(),
            Some(TYPED_ROWS_REFUSED)
        );
        assert_eq!(
            turn.export(workbook(json!({"artifact_id": allowed}))).await,
            None
        );
    }

    #[tokio::test]
    async fn a_lookup_or_a_failed_call_changes_nothing_for_the_conversation() {
        let turn = Turn::open(&mut session());
        let lookup = turn.fetch("lookup").await;
        turn.call("failed", json!({})).await;

        assert_eq!(turn.export(typed()).await, None);
        assert_eq!(
            turn.export(json!({"artifact_id": lookup})).await.as_deref(),
            Some(RESULT_REFUSED),
            "a lookup is not itself something to export"
        );
    }

    #[tokio::test]
    async fn the_next_turn_remembers_what_the_conversation_used() {
        let mut session = session();
        let first = Turn::open(&mut session);
        let allowed = first.fetch("allowed").await;
        first.fetch("refused").await;
        session.add_user_message("list them", None);
        session.add_assistant_message("here they are", 1);
        first.permission.save(&mut session);

        let next = ExportPermission::new(KEY);
        next.open(&mut session);

        assert_eq!(next.refusal(&typed()), Some(TYPED_ROWS_REFUSED));
        assert_eq!(next.refusal(&json!({"artifact_id": allowed})), None);
    }

    #[test]
    fn a_conversation_from_before_the_check_says_to_start_a_new_one() {
        let mut session = session();
        session.add_user_message("list them", None);
        let permission = ExportPermission::new(KEY);
        permission.open(&mut session);

        for input in [typed(), json!({"artifact_id": "art_1"})] {
            assert_eq!(permission.refusal(&input), Some(OLDER_CONVERSATION_REFUSED));
        }
        assert!(!permission.allows_typed_rows());
    }

    #[test]
    fn a_conversation_whose_first_turn_never_finished_is_not_an_older_one() {
        let mut session = session();
        ExportPermission::new(KEY).open(&mut session);
        session.add_user_message("list them", None);

        let permission = ExportPermission::new(KEY);
        permission.open(&mut session);

        assert_eq!(permission.refusal(&typed()), None);
    }

    #[test]
    fn turns_taken_while_the_check_was_off_count_as_older_ones() {
        let mut session = session();
        ExportPermission::new(KEY).open(&mut session);
        ExportPermission::forget(&mut session);
        session.add_user_message("list them", None);

        let permission = ExportPermission::new(KEY);
        permission.open(&mut session);

        assert_eq!(
            permission.refusal(&typed()),
            Some(OLDER_CONVERSATION_REFUSED)
        );
    }

    #[test]
    fn nothing_is_exportable_before_the_conversation_is_read() {
        let permission = ExportPermission::new(KEY);

        assert!(!permission.allows_typed_rows());
        assert_eq!(permission.refusal(&typed()), Some(TYPED_ROWS_REFUSED));
    }
}
