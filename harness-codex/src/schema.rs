//! Wire types for the Codex app-server protocol.
//!
//! Only the fields this harness reads are modeled. The server sends much more, and serde ignores
//! unknown fields, so a newer app server keeps working as long as the methods and the fields below
//! keep their meaning.

use serde::Deserialize;
use serde_json::Value;

/// Capabilities this harness requests during `initialize`.
///
/// `experimentalApi` gates `thread/settings/update`, which is the only way to apply a reasoning
/// effort to a thread before its first turn.
pub(crate) fn initialize_params() -> Value {
    serde_json::json!({
        "clientInfo": {
            "name": "t2code",
            "title": "t2code",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": true,
            "requestAttestation": false,
        },
    })
}

/// Source kinds passed to `thread/list`.
///
/// `thread/list` defaults to interactive sources only, hiding threads written by the CLI and by
/// `codex exec`. These are the kinds that can carry a user's own work, so listing them keeps the
/// picker from silently dropping history.
pub(crate) const THREAD_SOURCE_KINDS: [&str; 5] = ["cli", "exec", "appServer", "vscode", "unknown"];

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Thread {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) preview: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) updated_at: i64,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadListResponse {
    #[serde(default)]
    pub(crate) data: Vec<Thread>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadResponse {
    pub(crate) thread: Thread,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadReadResponse {
    pub(crate) thread: Thread,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Turn {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) items: Vec<Value>,
    #[serde(default)]
    pub(crate) items_view: String,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) error: Option<TurnError>,
}

impl Turn {
    /// Whether `items` holds the complete item list, so `thread/items/list` can be skipped.
    pub(crate) fn has_full_items(&self) -> bool {
        self.items_view == "full"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnError {
    #[serde(default)]
    pub(crate) message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadTurnsListResponse {
    #[serde(default)]
    pub(crate) data: Vec<Turn>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadItemsListResponse {
    #[serde(default)]
    pub(crate) data: Vec<ThreadItemEntry>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadItemEntry {
    #[serde(default)]
    pub(crate) item: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelListResponse {
    #[serde(default)]
    pub(crate) data: Vec<Model>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Model {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) supported_reasoning_efforts: Vec<ReasoningEffortOption>,
    #[serde(default)]
    pub(crate) default_reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) is_default: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReasoningEffortOption {
    pub(crate) reasoning_effort: String,
    #[serde(default)]
    pub(crate) description: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigReadResponse {
    #[serde(default)]
    pub(crate) config: Config,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Config {
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) model_reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStartResponse {
    #[serde(default)]
    pub(crate) turn: Option<Turn>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnNotification {
    #[serde(default)]
    pub(crate) turn: Option<Turn>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemNotification {
    #[serde(default)]
    pub(crate) item: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemDeltaNotification {
    #[serde(default)]
    pub(crate) item_id: String,
    #[serde(default)]
    pub(crate) delta: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadTokenUsageUpdatedNotification {
    #[serde(default)]
    pub(crate) token_usage: ThreadTokenUsage,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadTokenUsage {
    #[serde(default)]
    pub(crate) total: TokenUsageBreakdown,
    #[serde(default)]
    pub(crate) model_context_window: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenUsageBreakdown {
    #[serde(default)]
    pub(crate) total_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadNameUpdatedNotification {
    #[serde(default)]
    pub(crate) thread_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerRequestResolvedNotification {
    #[serde(default)]
    pub(crate) request_id: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandExecutionApprovalParams {
    #[serde(default)]
    pub(crate) command: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChangeApprovalParams {
    #[serde(default)]
    pub(crate) item_id: String,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) grant_root: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionsApprovalParams {
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) permissions: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpElicitationRequestParams {
    #[serde(default)]
    pub(crate) server_name: Option<String>,
    #[serde(default)]
    pub(crate) turn_id: Option<String>,
    /// Remaining fields depend on `mode`; see [`crate::elicitation`].
    #[serde(flatten)]
    pub(crate) rest: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolRequestUserInputParams {
    #[serde(default)]
    pub(crate) questions: Vec<ToolRequestUserInputQuestion>,
    #[serde(default = "default_true")]
    pub(crate) is_blocking: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolRequestUserInputQuestion {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) header: String,
    #[serde(default)]
    pub(crate) question: String,
    #[serde(default)]
    pub(crate) options: Option<Vec<ToolRequestUserInputOption>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolRequestUserInputOption {
    #[serde(default)]
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) description: String,
}

/// A `ThreadItem` the harness understands.
///
/// The protocol adds item kinds over time, so [`ThreadItem::parse`] never fails: anything it cannot
/// map becomes [`ThreadItem::Unknown`] and is dropped from the transcript instead of failing the
/// whole history load.
#[derive(Debug, Clone)]
pub(crate) enum ThreadItem {
    UserMessage(UserMessageItem),
    AgentMessage(AgentMessageItem),
    Reasoning(ReasoningItem),
    CommandExecution(CommandExecutionItem),
    FileChange(FileChangeItem),
    McpToolCall(McpToolCallItem),
    WebSearch(WebSearchItem),
    Plan { id: String },
    ImageView(ImageViewItem),
    ContextCompaction { id: String },
    FunctionCallOutput(FunctionCallOutputItem),
    DynamicToolCall(DynamicToolCallItem),
    CollabAgentToolCall(CollabAgentToolCallItem),
    Unknown { id: String },
}

impl ThreadItem {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.to_owned();
        let item_type = value.get("type")?.as_str()?;
        let parse = |item: Self| Some(item);
        match item_type {
            "userMessage" => {
                parse(deserialize::<UserMessageItem>(value, &id).map(ThreadItem::UserMessage)?)
            }
            "agentMessage" => {
                parse(deserialize::<AgentMessageItem>(value, &id).map(ThreadItem::AgentMessage)?)
            }
            "reasoning" => {
                parse(deserialize::<ReasoningItem>(value, &id).map(ThreadItem::Reasoning)?)
            }
            "commandExecution" => parse(
                deserialize::<CommandExecutionItem>(value, &id)
                    .map(ThreadItem::CommandExecution)?,
            ),
            "fileChange" => {
                parse(deserialize::<FileChangeItem>(value, &id).map(ThreadItem::FileChange)?)
            }
            "mcpToolCall" => {
                parse(deserialize::<McpToolCallItem>(value, &id).map(ThreadItem::McpToolCall)?)
            }
            "webSearch" => {
                parse(deserialize::<WebSearchItem>(value, &id).map(ThreadItem::WebSearch)?)
            }
            "plan" => Some(ThreadItem::Plan { id }),
            "imageView" => {
                parse(deserialize::<ImageViewItem>(value, &id).map(ThreadItem::ImageView)?)
            }
            "contextCompaction" => Some(ThreadItem::ContextCompaction { id }),
            "functionCallOutput" => parse(
                deserialize::<FunctionCallOutputItem>(value, &id)
                    .map(ThreadItem::FunctionCallOutput)?,
            ),
            "dynamicToolCall" => parse(
                deserialize::<DynamicToolCallItem>(value, &id).map(ThreadItem::DynamicToolCall)?,
            ),
            "collabAgentToolCall" => parse(
                deserialize::<CollabAgentToolCallItem>(value, &id)
                    .map(ThreadItem::CollabAgentToolCall)?,
            ),
            _ => Some(ThreadItem::Unknown { id }),
        }
    }

    pub(crate) fn id(&self) -> &str {
        match self {
            Self::UserMessage(item) => &item.id,
            Self::AgentMessage(item) => &item.id,
            Self::Reasoning(item) => &item.id,
            Self::CommandExecution(item) => &item.id,
            Self::FileChange(item) => &item.id,
            Self::McpToolCall(item) => &item.id,
            Self::WebSearch(item) => &item.id,
            Self::Plan { id } | Self::ContextCompaction { id } | Self::Unknown { id } => id,
            Self::ImageView(item) => &item.id,
            Self::FunctionCallOutput(item) => &item.id,
            Self::DynamicToolCall(item) => &item.id,
            Self::CollabAgentToolCall(item) => &item.id,
        }
    }
}

fn deserialize<T: for<'de> Deserialize<'de>>(value: &Value, _id: &str) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserMessageItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) content: Vec<UserInput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserInput {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) text: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentMessageItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReasoningItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) summary: Vec<String>,
    #[serde(default)]
    pub(crate) content: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandExecutionItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) aggregated_output: Option<String>,
    #[serde(default)]
    pub(crate) exit_code: Option<i32>,
    #[serde(default)]
    pub(crate) status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChangeItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) changes: Vec<FileUpdateChange>,
    #[serde(default)]
    pub(crate) status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileUpdateChange {
    #[serde(default)]
    pub(crate) path: String,
    #[serde(default)]
    pub(crate) kind: PatchChangeKind,
    #[serde(default)]
    pub(crate) diff: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PatchChangeKind {
    Add,
    Delete,
    Update {
        /// Set when the update also moves the file, which the transcript reports as a rename.
        #[serde(default)]
        move_path: Option<String>,
    },
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpToolCallItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) server: String,
    #[serde(default)]
    pub(crate) tool: String,
    #[serde(default)]
    pub(crate) arguments: Value,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) result: Option<McpToolCallResult>,
    #[serde(default)]
    pub(crate) error: Option<McpToolCallError>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpToolCallResult {
    #[serde(default)]
    pub(crate) content: Vec<Value>,
    #[serde(default)]
    pub(crate) structured_content: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpToolCallError {
    #[serde(default)]
    pub(crate) message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebSearchItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) query: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageViewItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FunctionCallOutputItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) output: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DynamicToolCallItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) tool: String,
    #[serde(default)]
    pub(crate) arguments: Value,
    #[serde(default)]
    pub(crate) status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CollabAgentToolCallItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) tool: Value,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) prompt: Option<String>,
    #[serde(default)]
    pub(crate) receiver_thread_ids: Vec<String>,
}
