mod elicitation;
mod error;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use elicitation::{
    ElicitationAction, ElicitationCustomAnswer, ElicitationField, ElicitationFieldKind,
    ElicitationForm, ElicitationMode, ElicitationOption, ElicitationRequest, ElicitationResponse,
    ElicitationStringFormat, ElicitationUrl, ElicitationValue,
};
pub use error::HarnessError;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use async_trait::async_trait;
use derive_more::{AsRef, Display, From};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct PromptInput {
    pub prompt: String,
    pub images: Vec<PromptImage>,
    pub model_settings: ModelSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub mime_type: String,
    pub data: std::sync::Arc<[u8]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSettings {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningEffort {
    pub effort: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessModel {
    pub id: String,
    pub display_name: String,
    pub reasoning_efforts: Vec<ReasoningEffort>,
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalog {
    pub models: Vec<HarnessModel>,
    pub default_settings: ModelSettings,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsage {
    pub used: u64,
    pub size: u64,
    pub cost: Option<ContextCost>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedThread {
    pub messages: Vec<ThreadMessage>,
    pub context_usage: Option<ContextUsage>,
    /// Title the harness reported while loading history, when it reported one.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextCost {
    pub amount: f64,
    pub currency: String,
}

/// Identifies a registered harness (for example, `"codex"` or `"antigravity"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Display, AsRef, From, Serialize, Deserialize)]
#[as_ref(str)]
#[from(forward)]
pub struct HarnessId(String);

impl HarnessId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl PartialEq<str> for HarnessId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for HarnessId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Version reported by the adapter binary a harness drives.
///
/// Pre-release and build suffixes are not represented, so `1.4.0-beta.2` reads as `1.4.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AdapterVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl AdapterVersion {
    #[must_use]
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Extracts the first version-like token from adapter output such as `codex-acp 1.4.0`.
    ///
    /// Missing components read as zero and suffixes after the numeric parts are ignored.
    #[must_use]
    pub fn parse(output: &str) -> Option<Self> {
        output.split_whitespace().find_map(parse_version_token)
    }
}

impl fmt::Display for AdapterVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_version_token(token: &str) -> Option<AdapterVersion> {
    let start = token.find(|character: char| character.is_ascii_digit())?;
    let rest = &token[start..];
    let end = rest
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(rest.len());
    let mut parts = rest[..end].trim_end_matches('.').split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    parts
        .next()
        .is_none()
        .then_some(AdapterVersion::new(major, minor, patch))
}

/// Adapter version range a harness supports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VersionRequirement {
    /// The upstream version scheme is unknown, so any adapter version is accepted.
    #[default]
    Any,
    /// The adapter must report at least this version.
    AtLeast(AdapterVersion),
}

impl VersionRequirement {
    #[must_use]
    pub const fn at_least(major: u64, minor: u64, patch: u64) -> Self {
        Self::AtLeast(AdapterVersion::new(major, minor, patch))
    }

    /// Describes how an observed version falls outside this requirement.
    ///
    /// Returns `None` when the requirement is open or the observed version is unknown.
    #[must_use]
    pub fn mismatch(self, observed: Option<AdapterVersion>) -> Option<String> {
        let Self::AtLeast(minimum) = self else {
            return None;
        };
        let observed = observed?;
        (observed < minimum).then(|| format!("expects {minimum} or newer, found {observed}"))
    }
}

/// Title shown for a thread the harness has not named yet.
pub const UNTITLED_THREAD_TITLE: &str = "Untitled";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessThread {
    pub id: String,
    pub harness_id: HarnessId,
    pub updated_at: Option<SystemTime>,
    pub name: Option<String>,
    /// First user message, matched by thread search.
    pub preview: String,
    pub working_dir: Option<PathBuf>,
    pub model: String,
    pub reasoning_effort: String,
}

impl HarnessThread {
    /// Title to display: the name the harness gave the thread, or a placeholder until it names one.
    pub fn title(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(UNTITLED_THREAD_TITLE)
    }

    /// Returns `true` when two thread records refer to the same harness thread and working directory.
    pub fn same_thread(&self, other: &Self) -> bool {
        self.harness_id == other.harness_id
            && self.id == other.id
            && self.working_dir == other.working_dir
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub id: TranscriptMessageId,
    pub content: ThreadMessageContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, From)]
#[from(forward)]
pub struct TranscriptMessageId(String);

impl TranscriptMessageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMessageContent {
    User {
        text: String,
        images: Vec<PromptImage>,
    },
    Assistant {
        text: String,
    },
    Activity(AgentActivity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    pub status: Option<ActivityStatus>,
    pub kind: AgentActivityKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentActivityKind {
    CommandExecution {
        /// Original command reported by the backend, including execution wrappers.
        command: String,
        /// Optional backend-provided display text. Use `command` when absent.
        display_command: Option<String>,
        output: Option<String>,
        exit_code: Option<i32>,
    },
    FileChange {
        change: FileChange,
    },
    Search {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    Read {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    Fetch {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    #[allow(dead_code)]
    ToolCall {
        name: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    McpCall {
        server: String,
        tool: String,
        input: serde_json::Value,
        output: Option<String>,
    },
    /// Reasoning the agent streamed while working on a turn.
    Thinking {
        text: String,
    },
    ContextCompaction {
        summary: String,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    pub diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { to: String },
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub id: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy)]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// An approval decision sent from a run handle to its backend.
pub struct ApprovalResponse {
    pub id: String,
    pub decision: ApprovalDecision,
}

/// A message injected into a session's active run, steering it.
pub struct SteerRequest {
    /// Identifies the submission for its acceptance or rejection event.
    pub id: String,
    pub text: String,
    pub images: Vec<PromptImage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStatus {
    Starting,
    Working,
    RunningInBackground,
    WaitingForApproval,
    WaitingForInput,
    Cancelling,
    Custom { text: String, show_spinner: bool },
}

impl AgentStatus {
    pub fn text(&self) -> &str {
        match self {
            Self::Starting => "Starting",
            Self::Working => "Working",
            Self::RunningInBackground => "Running in background",
            Self::WaitingForApproval => "Waiting for approval",
            Self::WaitingForInput => "Waiting for input",
            Self::Cancelling => "Cancelling",
            Self::Custom { text, .. } => text,
        }
    }

    pub fn show_spinner(&self) -> bool {
        match self {
            Self::Starting | Self::Working | Self::RunningInBackground | Self::Cancelling => true,
            Self::WaitingForApproval | Self::WaitingForInput => false,
            Self::Custom { show_spinner, .. } => *show_spinner,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RunEvent {
    Status(AgentStatus),
    ContextUsageUpdate(ContextUsage),
    ThreadIdChanged(String),
    /// Title the harness reports for the thread. `None` clears a title set earlier.
    ThreadTitleChanged(Option<String>),
    /// Incremental assistant text that the consumer should append to the item.
    AssistantTextDelta {
        item_id: TranscriptMessageId,
        delta: String,
    },
    /// Complete assistant text for an item, replacing any streamed text for that item.
    AssistantMessage {
        item_id: TranscriptMessageId,
        text: String,
    },
    /// A user message to append without sending another prompt.
    UserMessage {
        text: String,
    },
    Activity {
        item_id: TranscriptMessageId,
        activity: AgentActivity,
    },
    /// Removes an activity that a backend update no longer represents.
    ActivityRemoved {
        item_id: TranscriptMessageId,
    },
    /// The backend injected a steer into the active run.
    SteerAccepted {
        id: String,
        text: String,
    },
    /// The backend rejected a steer for the active run.
    SteerRejected {
        id: String,
        error: HarnessError,
    },
    Diagnostic(String),
    ApprovalRequired(ApprovalRequest),
    ApprovalResolved {
        id: String,
    },
    ElicitationRequired(ElicitationRequest),
    ElicitationResolved {
        id: String,
    },
    Finished(RunOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Succeeded,
    Failed(HarnessError),
    Cancelled,
}

/// Requests from the app to a backend's session task, sent through a [`SessionHandle`].
///
/// Backends receive these on the channel passed to [`SessionHandle::new`].
pub enum SessionCommand {
    Prompt {
        input: PromptInput,
        ack: oneshot::Sender<Result<()>>,
    },
    Steer(SteerRequest),
    Approval(ApprovalResponse),
    Elicitation(ElicitationResponse),
    CancelTurn,
    Fork {
        ack: oneshot::Sender<Result<String>>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
}

const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Persistent handle to an open thread session.
///
/// A single `SessionHandle` spans multiple prompt turns and receives post-turn
/// updates and approval requests while the session stays open. Calling
/// [`Self::cancel_turn`] requests cancellation of ongoing work. Calling [`Self::close`]
/// or dropping the handle tears down the session.
pub struct SessionHandle {
    events: mpsc::Receiver<RunEvent>,
    commands: mpsc::UnboundedSender<SessionCommand>,
    shutdown: CancellationToken,
    supports_steering: bool,
}

impl SessionHandle {
    /// Creates a session handle from backend-owned event/command channels and a shutdown token.
    pub fn new(
        events: mpsc::Receiver<RunEvent>,
        commands: mpsc::UnboundedSender<SessionCommand>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            events,
            commands,
            shutdown,
            supports_steering: true,
        }
    }

    /// Configures whether [`Self::steer`] accepts steers.
    #[must_use]
    pub fn with_steering(mut self, enabled: bool) -> Self {
        self.supports_steering = enabled;
        self
    }

    pub async fn next_event(&mut self) -> Option<RunEvent> {
        self.events.recv().await
    }

    pub fn poll_next_event(
        &mut self,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<RunEvent>> {
        self.events.poll_recv(context)
    }

    /// Sends a prompt turn to this session and waits for the backend to accept it.
    pub async fn send_prompt(&self, input: PromptInput) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::Prompt { input, ack: ack_tx })
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?;
        ack_rx
            .await
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?
    }

    /// Requests cancellation without closing the session. Returns whether the command was sent.
    pub fn cancel_turn(&self) -> bool {
        self.commands.send(SessionCommand::CancelTurn).is_ok()
    }

    /// Injects a tracked steer without waiting for the backend to confirm it.
    pub fn steer(&self, id: String, text: String, images: Vec<PromptImage>) -> Result<()> {
        if !self.supports_steering {
            anyhow::bail!("this harness does not support steering");
        }
        self.commands
            .send(SessionCommand::Steer(SteerRequest { id, text, images }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Responds to an approval request from either the active turn or a background task.
    pub async fn respond(&self, id: String, decision: ApprovalDecision) -> Result<()> {
        self.commands
            .send(SessionCommand::Approval(ApprovalResponse { id, decision }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Responds to a structured request from the backend.
    pub async fn respond_elicitation(&self, id: String, action: ElicitationAction) -> Result<()> {
        self.commands
            .send(SessionCommand::Elicitation(ElicitationResponse {
                id,
                action,
            }))
            .map_err(|_| anyhow::anyhow!("the session has already ended"))
    }

    /// Forks this session on its own connection and returns the new thread ID.
    pub async fn fork(&self) -> Result<String> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::Fork { ack: ack_tx })
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?;
        ack_rx
            .await
            .map_err(|_| anyhow::anyhow!("the session has already ended"))?
    }

    /// Gracefully closes the session and waits briefly for backend cleanup.
    pub async fn close(self) {
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .commands
            .send(SessionCommand::Close { done: done_tx })
            .is_ok()
        {
            let _ = timeout(SESSION_CLOSE_TIMEOUT, done_rx).await;
        }
        self.shutdown.cancel();
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[async_trait]
pub trait Harness: Send + Sync {
    fn id(&self) -> &'static str;

    fn display_name(&self) -> &'static str {
        self.id()
    }

    /// Returns whether the harness backend is installed and available on this machine.
    fn is_installed(&self) -> bool {
        true
    }

    /// Adapter version range this harness supports.
    ///
    /// Defaults to [`VersionRequirement::Any`], which accepts every adapter version.
    fn version_requirement(&self) -> VersionRequirement {
        VersionRequirement::Any
    }

    /// Version reported by the installed adapter, or `None` when it cannot be determined.
    async fn adapter_version(&self) -> Option<AdapterVersion> {
        None
    }

    /// Warns when the installed adapter falls outside [`Self::version_requirement`].
    async fn version_warning(&self) -> Option<String> {
        let requirement = self.version_requirement();
        if requirement == VersionRequirement::Any {
            return None;
        }
        requirement
            .mismatch(self.adapter_version().await)
            .map(|mismatch| format!("{} adapter {mismatch}", self.display_name()))
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>>;

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog>;

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
    ) -> Result<HarnessThread>;

    async fn archive_thread(&self, working_dir: &Path, thread_id: &str) -> Result<()>;

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread>;

    /// Opens a persistent session handle for the given thread.
    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle>;
}

/// Ordered collection of harnesses available to the application.
///
/// The first registered harness acts as the default when no explicit harness is selected.
#[derive(Clone, Default)]
pub struct HarnessRegistry {
    harnesses: Vec<Arc<dyn Harness>>,
}

impl HarnessRegistry {
    #[must_use]
    pub fn new(harnesses: Vec<Arc<dyn Harness>>) -> Self {
        Self { harnesses }
    }

    /// Appends a harness to the registry, preserving registration order.
    #[must_use]
    pub fn with(mut self, harness: impl Harness + 'static) -> Self {
        self.harnesses.push(Arc::new(harness));
        self
    }

    /// Appends a harness to the registry only if [`Harness::is_installed`] returns `true`.
    #[must_use]
    pub fn with_if_installed(self, harness: impl Harness + 'static) -> Self {
        if harness.is_installed() {
            self.with(harness)
        } else {
            self
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Harness>> {
        self.harnesses.iter()
    }

    pub fn as_slice(&self) -> &[Arc<dyn Harness>] {
        &self.harnesses
    }

    pub fn is_empty(&self) -> bool {
        self.harnesses.is_empty()
    }

    pub fn len(&self) -> usize {
        self.harnesses.len()
    }
}

/// One or more harnesses that can list threads/models and execute thread operations.
pub trait HarnessSet: Send + Sync {
    /// Returns all available harnesses in registration order.
    fn harnesses(&self) -> Vec<&dyn Harness>;

    /// Looks up a harness by its identifier.
    fn harness(&self, id: &HarnessId) -> Option<&dyn Harness> {
        self.harnesses()
            .into_iter()
            .find(|harness| harness.id() == id.as_str())
    }

    /// Returns the first registered harness, or `None` if no harnesses are configured.
    fn default_harness(&self) -> Option<&dyn Harness> {
        self.harnesses().into_iter().next()
    }

    /// Resolves `id` to a registered harness, falling back to [`Self::default_harness`] when
    /// `id` is `None` or empty.
    ///
    /// Returns an error if a non-empty `id` does not match any registered harness, or if the
    /// set is empty.
    fn resolve_harness(&self, id: Option<&HarnessId>) -> Result<&dyn Harness> {
        match id.filter(|id| !id.is_empty()) {
            Some(id) => self
                .harness(id)
                .ok_or_else(|| anyhow::anyhow!("Unknown harness '{id}'")),
            None => self
                .default_harness()
                .ok_or_else(|| anyhow::anyhow!("No harnesses configured")),
        }
    }
}

impl<H: Harness> HarnessSet for H {
    fn harnesses(&self) -> Vec<&dyn Harness> {
        vec![self]
    }
}

impl HarnessSet for HarnessRegistry {
    fn harnesses(&self) -> Vec<&dyn Harness> {
        self.harnesses.iter().map(Arc::as_ref).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct StubHarness {
        id: &'static str,
        installed: bool,
        requirement: VersionRequirement,
        observed: Option<AdapterVersion>,
    }

    #[async_trait]
    impl Harness for StubHarness {
        fn id(&self) -> &'static str {
            self.id
        }

        fn is_installed(&self) -> bool {
            self.installed
        }

        fn version_requirement(&self) -> VersionRequirement {
            self.requirement
        }

        async fn adapter_version(&self) -> Option<AdapterVersion> {
            self.observed
        }

        async fn list_threads(&self, _working_dir: &Path) -> Result<Vec<HarnessThread>> {
            Ok(Vec::new())
        }

        async fn list_models(&self, _working_dir: &Path) -> Result<ModelCatalog> {
            Ok(ModelCatalog {
                models: Vec::new(),
                default_settings: ModelSettings::default(),
            })
        }

        async fn create_thread(
            &self,
            _working_dir: &Path,
            _settings: &ModelSettings,
        ) -> Result<HarnessThread> {
            Err(HarnessError::NotInstalled.into())
        }

        async fn archive_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<()> {
            Ok(())
        }

        async fn load_thread(&self, _working_dir: &Path, _thread_id: &str) -> Result<LoadedThread> {
            Ok(LoadedThread::default())
        }

        async fn open_session(
            &self,
            _working_dir: &Path,
            _thread_id: &str,
        ) -> Result<SessionHandle> {
            Err(HarnessError::NotInstalled.into())
        }
    }

    #[test]
    fn with_if_installed_keeps_only_installed_harnesses_in_order() {
        let registry = HarnessRegistry::default()
            .with_if_installed(StubHarness {
                id: "missing",
                installed: false,
                ..StubHarness::default()
            })
            .with_if_installed(StubHarness {
                id: "first",
                installed: true,
                ..StubHarness::default()
            })
            .with_if_installed(StubHarness {
                id: "second",
                installed: true,
                ..StubHarness::default()
            });

        let ids = registry
            .harnesses()
            .into_iter()
            .map(Harness::id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(registry.default_harness().map(Harness::id), Some("first"));
    }

    #[test]
    fn is_not_installed_matches_direct_and_wrapped_errors() {
        let direct = anyhow::Error::from(HarnessError::NotInstalled);
        assert!(HarnessError::is_not_installed(&direct));

        let wrapped = anyhow::Error::from(HarnessError::NotInstalled).context("listing failed");
        assert!(HarnessError::is_not_installed(&wrapped));

        let other = anyhow::Error::from(HarnessError::Timeout);
        assert!(!HarnessError::is_not_installed(&other));
    }

    #[test]
    fn parses_versions_from_adapter_output() {
        assert_eq!(
            AdapterVersion::parse("codex-acp 1.4.0"),
            Some(AdapterVersion::new(1, 4, 0))
        );
        assert_eq!(
            AdapterVersion::parse("v0.13.2"),
            Some(AdapterVersion::new(0, 13, 2))
        );
        assert_eq!(
            AdapterVersion::parse("claude-agent-acp/2.1.0 (build 7f3a9c)"),
            Some(AdapterVersion::new(2, 1, 0))
        );
        assert_eq!(
            AdapterVersion::parse("1.9"),
            Some(AdapterVersion::new(1, 9, 0))
        );
        assert_eq!(
            AdapterVersion::parse("vibe-acp 1.0.0-rc.3"),
            Some(AdapterVersion::new(1, 0, 0))
        );
        assert_eq!(
            AdapterVersion::parse("3.2.1+build.5"),
            Some(AdapterVersion::new(3, 2, 1))
        );
        assert_eq!(AdapterVersion::parse(""), None);
        assert_eq!(AdapterVersion::parse("unknown"), None);
        assert_eq!(AdapterVersion::parse("released 2025-01-02"), None);
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(AdapterVersion::new(1, 10, 0) > AdapterVersion::new(1, 9, 9));
        assert!(AdapterVersion::new(2, 0, 0) > AdapterVersion::new(1, 99, 99));
        assert_eq!(
            VersionRequirement::at_least(1, 4, 0).mismatch(Some(AdapterVersion::new(1, 3, 9))),
            Some("expects 1.4.0 or newer, found 1.3.9".to_owned())
        );
        assert_eq!(
            VersionRequirement::at_least(1, 4, 0).mismatch(Some(AdapterVersion::new(2, 0, 0))),
            None
        );
        assert_eq!(
            VersionRequirement::Any.mismatch(Some(AdapterVersion::new(0, 0, 1))),
            None
        );
    }

    #[tokio::test]
    async fn warns_when_the_installed_adapter_is_older_than_declared() {
        let harness = StubHarness {
            id: "stub",
            installed: true,
            requirement: VersionRequirement::at_least(1, 4, 0),
            observed: Some(AdapterVersion::new(1, 3, 9)),
        };
        assert_eq!(
            harness.version_warning().await.as_deref(),
            Some("stub adapter expects 1.4.0 or newer, found 1.3.9")
        );
    }

    #[tokio::test]
    async fn does_not_warn_without_a_requirement_or_a_known_version() {
        let unknown_version = StubHarness {
            id: "stub",
            installed: true,
            requirement: VersionRequirement::at_least(1, 4, 0),
            observed: None,
        };
        assert_eq!(unknown_version.version_warning().await, None);

        let any_requirement = StubHarness {
            id: "stub",
            installed: true,
            observed: Some(AdapterVersion::new(0, 0, 1)),
            ..StubHarness::default()
        };
        assert_eq!(any_requirement.version_warning().await, None);
    }
}
