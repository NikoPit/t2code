//! Generic Agent Client Protocol (ACP) harness implementation for `t2code`.

mod activity;
mod connection;
mod elicitation;
mod error;
mod macros;
mod models;
mod run;
mod transcript;

#[doc(hidden)]
pub mod __private {
    pub use anyhow;
    pub use async_trait;
    pub use t2code_harness;
}

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicU64},
};

pub use agent_client_protocol::AcpAgentConfig;
use agent_client_protocol::{
    Agent, Client, UntypedMessage,
    v1::{
        ConnectionTo,
        schema::{
            ArchiveSessionRequest, CreateElicitationRequest, InitializeResponse,
            ListSessionsRequest, LoadSessionRequest, Meta, NewSessionRequest, SessionArchiveFilter,
            SessionId, SessionNotification, SessionOptionsRequest, SessionUpdate,
        },
    },
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use t2code_harness::{
    ElicitationAction, ElicitationCustomAnswer, ElicitationRequest, Harness, HarnessError,
    HarnessId, HarnessThread, LoadedThread, ModelCatalog, ModelSettings, PermissionMode,
    SessionHandle,
};
use tokio::time::timeout;

#[cfg(test)]
use connection::TestTransportFactory;
use connection::{
    REQUEST_TIMEOUT, build_transport, close_session_if_supported, initialize_connection,
    is_command_installed, resolve_cwd, send_request, send_request_raw,
};
use error::{is_fatal_session_error, is_not_found};
use models::{
    active_thread_model_info, apply_model_settings, apply_permission_mode,
    apply_session_config_overrides, catalog_from_config_options, meta_model_info,
    model_display_names,
};
use transcript::UpdateReducer;

#[derive(Default)]
pub(crate) struct ModelMetadataCache {
    default_model: Option<String>,
    default_reasoning_effort: Option<String>,
    display_names: HashMap<String, String>,
    by_session: HashMap<String, (Option<String>, Option<String>)>,
}

impl ModelMetadataCache {
    pub(crate) fn record_defaults(
        &mut self,
        options: &[agent_client_protocol::v1::schema::SessionConfigOption],
    ) {
        self.display_names.extend(model_display_names(options));
        let (model, effort) = active_thread_model_info(options, &ModelSettings::default());
        if model.is_some() {
            self.default_model = model;
        }
        if effort.is_some() {
            self.default_reasoning_effort = effort;
        }
    }

    pub(crate) fn record_session(
        &mut self,
        session_id: &str,
        options: &[agent_client_protocol::v1::schema::SessionConfigOption],
        fallback: &ModelSettings,
    ) -> (Option<String>, Option<String>) {
        self.display_names.extend(model_display_names(options));
        let (model, effort) = active_thread_model_info(options, fallback);
        if model.is_some() || effort.is_some() {
            self.by_session
                .insert(session_id.to_owned(), (model.clone(), effort.clone()));
        }
        (model, effort)
    }

    fn resolve_listed_session(
        &self,
        session_id: &str,
        meta: Option<&agent_client_protocol::v1::schema::Meta>,
    ) -> (Option<String>, Option<String>) {
        let (meta_model, meta_effort) = meta_model_info(meta, &self.display_names);
        let cached = self.by_session.get(session_id);
        let model = meta_model
            .or_else(|| cached.and_then(|(model, _)| model.clone()))
            .or_else(|| self.default_model.clone());
        let reasoning_effort = meta_effort
            .or_else(|| cached.and_then(|(_, effort)| effort.clone()))
            .or_else(|| self.default_reasoning_effort.clone());
        (model, reasoning_effort)
    }
}

/// Adapter-specific extensions to standard ACP elicitation.
#[derive(Clone, Copy)]
pub struct ElicitationHooks {
    /// Reads adapter metadata, using the decoded request to validate field references.
    pub request_options: fn(&CreateElicitationRequest, &ElicitationRequest) -> ElicitationOptions,
    /// Returns the local transcript text for a submitted response, when applicable.
    pub reply_text: fn(&ElicitationRequest, &ElicitationAction) -> Option<String>,
}

/// Adapter-specific settings for an incoming elicitation.
pub struct ElicitationOptions {
    /// Whether the agent pauses its work until the user answers.
    pub blocks_turn: bool,
    /// Maps each choice field to its custom answer configuration.
    pub custom_answers: BTreeMap<String, ElicitationCustomAnswer>,
}

/// Maps `t2code` [`PermissionMode`] values to an ACP adapter's session config option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionModeConfig {
    pub config_id: &'static str,
    pub read_only: Option<&'static str>,
    pub auto: Option<&'static str>,
    pub full_access: Option<&'static str>,
}

impl PermissionModeConfig {
    /// Returns the adapter's config option value for `mode`, if supported.
    #[must_use]
    pub fn value_for(&self, mode: PermissionMode) -> Option<&'static str> {
        match mode {
            PermissionMode::ReadOnly => self.read_only,
            PermissionMode::Auto => self.auto,
            PermissionMode::FullAccess => self.full_access,
        }
    }
}

/// A generic `t2code` harness backed by any stdio Agent Client Protocol (ACP) agent.
#[derive(Clone)]
pub struct AcpHarness {
    id: HarnessId,
    display_name: &'static str,
    config: AcpAgentConfig,
    permission_modes: Option<PermissionModeConfig>,
    session_configs: Vec<(String, String)>,
    hidden_tool_call_id_prefixes: Vec<String>,
    elicitation_hooks: Option<ElicitationHooks>,
    client_meta: Option<Meta>,
    pending_first_turn: Arc<Mutex<HashSet<String>>>,
    model_cache: Arc<Mutex<ModelMetadataCache>>,
    next_run_id: Arc<AtomicU64>,
    #[cfg(test)]
    test_transport: Option<TestTransportFactory>,
}

impl fmt::Debug for AcpHarness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpHarness")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("config", &self.config)
            .field("permission_modes", &self.permission_modes)
            .field("session_configs", &self.session_configs)
            .field(
                "hidden_tool_call_id_prefixes",
                &self.hidden_tool_call_id_prefixes,
            )
            .field("elicitation_hooks", &self.elicitation_hooks.is_some())
            .finish()
    }
}

impl AcpHarness {
    /// Creates an ACP harness targeting the given agent executable or command name.
    #[must_use]
    pub fn new(command: impl Into<PathBuf>) -> Self {
        Self::from_config(AcpAgentConfig::new(command))
    }

    /// Creates an ACP harness from an existing `AcpAgentConfig`.
    #[must_use]
    pub fn from_config(config: AcpAgentConfig) -> Self {
        Self {
            id: HarnessId::from("acp"),
            display_name: "ACP",
            config,
            permission_modes: None,
            session_configs: Vec::new(),
            hidden_tool_call_id_prefixes: Vec::new(),
            elicitation_hooks: None,
            client_meta: None,
            pending_first_turn: Arc::new(Mutex::new(HashSet::new())),
            model_cache: Arc::new(Mutex::new(ModelMetadataCache::default())),
            next_run_id: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            test_transport: None,
        }
    }

    /// Configures how [`PermissionMode`] values map to an ACP session config option.
    #[must_use]
    pub fn with_permission_modes(mut self, permission_modes: Option<PermissionModeConfig>) -> Self {
        self.permission_modes = permission_modes;
        self
    }

    /// Registers elicitation extensions for this harness's adapter.
    #[must_use]
    pub fn with_elicitation_hooks(mut self, hooks: ElicitationHooks) -> Self {
        self.elicitation_hooks = Some(hooks);
        self
    }

    /// Sets the stable harness identifier used for persisted app state.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<HarnessId>) -> Self {
        self.id = id.into();
        self
    }

    /// Sets the human-readable harness name displayed in the UI.
    #[must_use]
    pub fn with_display_name(mut self, display_name: &'static str) -> Self {
        self.display_name = display_name;
        self
    }

    /// Sets both the identifier and display name.
    #[must_use]
    pub fn identity(mut self, id: impl Into<HarnessId>, display_name: &'static str) -> Self {
        self.id = id.into();
        self.display_name = display_name;
        self
    }

    /// Hides activities whose ACP tool call IDs start with the supplied prefix.
    #[must_use]
    pub fn hide_tool_call_id_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.hidden_tool_call_id_prefixes.push(prefix.into());
        self
    }

    /// Appends one command-line argument passed to the ACP agent executable.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.config = self.config.arg(arg);
        self
    }

    /// Appends command-line arguments passed to the ACP agent executable.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config = self.config.args(args);
        self
    }

    /// Sets an environment variable for the spawned ACP agent process.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.config = self.config.env(name, value);
        self
    }

    /// Sets multiple environment variables for the spawned ACP agent process.
    #[must_use]
    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.config = self.config.envs(envs);
        self
    }

    /// Sets a default ACP session config option applied when creating or starting sessions.
    #[must_use]
    pub fn session_config(
        mut self,
        config_id: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let config_id = config_id.into();
        let value = value.into();
        if let Some((_, existing)) = self
            .session_configs
            .iter_mut()
            .find(|(id, _)| id == &config_id)
        {
            *existing = value;
        } else {
            self.session_configs.push((config_id, value));
        }
        self
    }

    /// Adds metadata to the client capabilities sent during ACP initialization.
    #[must_use]
    pub fn with_client_meta(mut self, meta: Meta) -> Self {
        self.client_meta = Some(meta);
        self
    }

    /// Returns the subprocess configuration used to spawn the ACP agent.
    #[must_use]
    pub fn config(&self) -> &AcpAgentConfig {
        &self.config
    }

    fn clear_archived_thread_cache(&self, thread_id: &str) {
        self.pending_first_turn
            .lock()
            .expect("pending_first_turn lock poisoned")
            .remove(thread_id);
        self.model_cache
            .lock()
            .expect("model_cache lock poisoned")
            .by_session
            .remove(thread_id);
    }

    #[cfg(test)]
    pub(crate) fn with_transport<F>(mut self, factory: F) -> Self
    where
        F: Fn() -> agent_client_protocol::DynConnectTo<Client> + Send + Sync + 'static,
    {
        self.test_transport = Some(Arc::new(factory));
        self
    }

    fn transport(&self) -> agent_client_protocol::DynConnectTo<Client> {
        #[cfg(test)]
        let transport = build_transport(&self.config, self.test_transport.as_ref());
        #[cfg(not(test))]
        let transport = build_transport(&self.config);
        transport
    }

    async fn with_connection<T, F, Fut>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(ConnectionTo<Agent>, InitializeResponse) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T>> + Send,
    {
        if !self.is_installed() {
            return Err(HarnessError::NotInstalled.into());
        }
        let display_name = self.display_name;
        let client_meta = self.client_meta.clone();
        let transport = self.transport();
        let outcome = Arc::new(Mutex::new(None::<Result<T>>));
        let outcome_slot = Arc::clone(&outcome);

        let connection_result = Client
            .v1()
            .name("t2code")
            .connect_with(transport, async move |connection| {
                let result = async {
                    let initialize =
                        initialize_connection(&connection, display_name, client_meta).await?;
                    op(connection, initialize).await
                }
                .await;
                *outcome_slot.lock().expect("outcome lock poisoned") = Some(result);
                Ok(())
            })
            .await;

        if let Some(result) = outcome.lock().expect("outcome lock poisoned").take() {
            return result;
        }
        Err(connection_result
            .err()
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("{display_name} closed without returning a result")))
    }
}

fn supports_air_session_archive(meta: Option<&Meta>) -> bool {
    meta.and_then(|meta| meta.get("jetbrains"))
        .and_then(|jetbrains| jetbrains.get("air"))
        .and_then(|air| air.get("capabilities"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|capability| capability.as_str() == Some("sessionArchive"))
        })
}

async fn archive_thread_standard(
    connection: &ConnectionTo<Agent>,
    display_name: &str,
    thread_id: &str,
) -> Result<()> {
    let session_id = SessionId::new(thread_id.to_owned());
    match send_request_raw(
        connection,
        ArchiveSessionRequest::new(session_id),
        REQUEST_TIMEOUT,
        || format!("{display_name} session archiving timed out"),
    )
    .await?
    {
        Ok(_) => Ok(()),
        Err(error) if is_not_found(&error) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("could not archive {display_name} session"))
        }
    }
}

async fn archive_thread_extended(
    connection: &ConnectionTo<Agent>,
    display_name: &str,
    thread_id: &str,
) -> Result<()> {
    let request = UntypedMessage::new(
        "_session/archive",
        serde_json::json!({ "sessionId": thread_id }),
    )?;
    match send_request_raw(connection, request, REQUEST_TIMEOUT, || {
        format!("{display_name} session archiving timed out")
    })
    .await?
    {
        Ok(_) => Ok(()),
        Err(error) if is_not_found(&error) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("could not archive {display_name} session"))
        }
    }
}

#[async_trait]
impl Harness for AcpHarness {
    fn id(&self) -> &HarnessId {
        &self.id
    }

    fn display_name(&self) -> &str {
        self.display_name
    }

    fn is_installed(&self) -> bool {
        #[cfg(test)]
        if self.test_transport.is_some() {
            return true;
        }
        is_command_installed(self.config.command())
    }

    async fn list_threads(&self, working_dir: &Path) -> Result<Vec<HarnessThread>> {
        let cwd = resolve_cwd(working_dir).map_err(error::normalize)?;
        let harness_id = self.id.clone();
        let display_name = self.display_name;
        let model_cache = Arc::clone(&self.model_cache);

        self.with_connection(move |connection, initialize| async move {
            if initialize
                .agent_capabilities
                .session_capabilities
                .list
                .is_none()
            {
                return Ok(Vec::new());
            }

            let exclude_archived = initialize
                .agent_capabilities
                .session_capabilities
                .archive
                .is_some();
            let mut raw_sessions = Vec::new();
            let mut cursor = None;
            let mut seen_cursors = HashSet::new();

            loop {
                let mut request = ListSessionsRequest::new().cursor(cursor);
                if exclude_archived {
                    request = request.archived(SessionArchiveFilter::Exclude);
                }

                let page = send_request(
                    &connection,
                    request,
                    || format!("{display_name} session listing timed out"),
                    || format!("could not list {display_name} sessions"),
                )
                .await?;

                raw_sessions.extend(page.sessions);

                match page.next_cursor {
                    Some(next_cursor) if seen_cursors.insert(next_cursor.clone()) => {
                        cursor = Some(next_cursor);
                    }
                    Some(_) => {
                        bail!("{display_name} returned a repeated session-list cursor");
                    }
                    None => break,
                }
            }

            let has_cached_defaults = model_cache
                .lock()
                .expect("model_cache lock poisoned")
                .default_model
                .is_some();
            if !raw_sessions.is_empty() {
                if initialize
                    .agent_capabilities
                    .session_capabilities
                    .options
                    .is_some()
                {
                    if let Ok(Ok(options_response)) = timeout(
                        REQUEST_TIMEOUT,
                        connection
                            .send_request(SessionOptionsRequest::new(cwd))
                            .block_task(),
                    )
                    .await
                        && let Some(options) = options_response.config_options
                    {
                        model_cache
                            .lock()
                            .expect("model_cache lock poisoned")
                            .record_defaults(&options);
                    }
                } else if !has_cached_defaults
                    && let Ok(Ok(new_response)) = timeout(
                        REQUEST_TIMEOUT,
                        connection
                            .send_request(NewSessionRequest::new(cwd))
                            .block_task(),
                    )
                    .await
                {
                    if let Some(options) = new_response.config_options {
                        model_cache
                            .lock()
                            .expect("model_cache lock poisoned")
                            .record_defaults(&options);
                    }
                    close_session_if_supported(&connection, &initialize, new_response.session_id)
                        .await;
                }
            }

            let cache = model_cache.lock().expect("model_cache lock poisoned");
            let threads = raw_sessions
                .into_iter()
                .map(|info| {
                    let id = info.session_id.to_string();
                    let (model, reasoning_effort) =
                        cache.resolve_listed_session(&id, info.meta.as_ref());
                    HarnessThread {
                        id,
                        harness_id: harness_id.clone(),
                        updated_at: info
                            .updated_at
                            .as_deref()
                            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                            .map(Into::into),
                        name: info.title.filter(|title| !title.trim().is_empty()),
                        preview: String::new(),
                        working_dir: (!info.cwd.as_os_str().is_empty()).then_some(info.cwd),
                        model,
                        reasoning_effort,
                    }
                })
                .collect();

            Ok(threads)
        })
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn list_models(&self, working_dir: &Path) -> Result<ModelCatalog> {
        let cwd = resolve_cwd(working_dir).map_err(error::normalize)?;
        let display_name = self.display_name;
        let model_cache = Arc::clone(&self.model_cache);

        self.with_connection(move |connection, initialize| async move {
            let config_options = if initialize
                .agent_capabilities
                .session_capabilities
                .options
                .is_some()
            {
                send_request(
                    &connection,
                    SessionOptionsRequest::new(cwd),
                    || format!("{display_name} session options timed out"),
                    || format!("could not fetch {display_name} session options"),
                )
                .await?
                .config_options
                .unwrap_or_default()
            } else {
                let response = send_request(
                    &connection,
                    NewSessionRequest::new(cwd),
                    || format!("{display_name} model discovery timed out"),
                    || format!("could not query {display_name} models"),
                )
                .await?;
                let options = response.config_options.unwrap_or_default();
                close_session_if_supported(&connection, &initialize, response.session_id).await;
                options
            };

            model_cache
                .lock()
                .expect("model_cache lock poisoned")
                .record_defaults(&config_options);

            Ok(catalog_from_config_options(&config_options))
        })
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn create_thread(
        &self,
        working_dir: &Path,
        settings: &ModelSettings,
        permission_mode: PermissionMode,
    ) -> Result<HarnessThread> {
        let original_working_dir = working_dir.to_path_buf();
        let cwd = resolve_cwd(working_dir).map_err(error::normalize)?;
        let settings = settings.clone();
        let permission_modes = self.permission_modes;
        let session_configs = self.session_configs.clone();
        let harness_id = self.id.clone();
        let display_name = self.display_name;
        let pending_first_turn = Arc::clone(&self.pending_first_turn);
        let model_cache = Arc::clone(&self.model_cache);

        self.with_connection(move |connection, initialize| async move {
            let response = send_request(
                &connection,
                NewSessionRequest::new(cwd),
                || format!("{display_name} session creation timed out"),
                || format!("could not create {display_name} session"),
            )
            .await?;

            let session_id = response.session_id;
            let config_options = apply_model_settings(
                &connection,
                &session_id,
                response.config_options.unwrap_or_default(),
                &settings,
            )
            .await?;
            let config_options = apply_permission_mode(
                &connection,
                &session_id,
                config_options,
                permission_modes,
                permission_mode,
            )
            .await?;
            let config_options = apply_session_config_overrides(
                &connection,
                &session_id,
                config_options,
                &session_configs,
            )
            .await?;

            let id = session_id.to_string();
            let (model, reasoning_effort) = model_cache
                .lock()
                .expect("model_cache lock poisoned")
                .record_session(&id, &config_options, &settings);
            close_session_if_supported(&connection, &initialize, session_id).await;

            pending_first_turn
                .lock()
                .expect("pending_first_turn lock poisoned")
                .insert(id.clone());

            Ok(HarnessThread {
                id,
                harness_id,
                updated_at: Some(std::time::SystemTime::now()),
                name: None,
                preview: String::new(),
                working_dir: Some(original_working_dir),
                model,
                reasoning_effort,
            })
        })
        .await
        .map_err(|error| error::normalize(error).into())
    }

    async fn archive_thread(&self, _working_dir: &Path, thread_id: &str) -> Result<()> {
        let thread_id = thread_id.to_owned();
        let cache_thread_id = thread_id.clone();
        let display_name = self.display_name;
        let result = self
            .with_connection(move |connection, initialize| async move {
                if supports_air_session_archive(initialize.meta.as_ref()) {
                    archive_thread_extended(&connection, display_name, &thread_id).await
                } else if initialize
                    .agent_capabilities
                    .session_capabilities
                    .archive
                    .is_some()
                {
                    archive_thread_standard(&connection, display_name, &thread_id).await
                } else {
                    bail!("{display_name} does not support archiving sessions");
                }
            })
            .await
            .map_err(|error| error::normalize(error).into());

        if result.is_ok() {
            self.clear_archived_thread_cache(&cache_thread_id);
        }
        result
    }

    async fn load_thread(&self, working_dir: &Path, thread_id: &str) -> Result<LoadedThread> {
        if !self.is_installed() {
            return Err(HarnessError::NotInstalled.into());
        }
        let cwd = resolve_cwd(working_dir).map_err(error::normalize)?;
        let target_session_id = SessionId::new(thread_id.to_owned());
        let display_name = self.display_name;
        let is_turnless = self
            .pending_first_turn
            .lock()
            .expect("pending_first_turn lock poisoned")
            .contains(thread_id);
        let model_cache = Arc::clone(&self.model_cache);
        let hidden_tool_call_id_prefixes = self.hidden_tool_call_id_prefixes.clone();
        let client_meta = self.client_meta.clone();
        let transport = self.transport();

        let replayed = Arc::new(Mutex::new(Vec::<SessionUpdate>::new()));
        let replayed_handler = Arc::clone(&replayed);
        let filter_session_id = target_session_id.clone();

        let outcome = Arc::new(Mutex::new(None::<Result<LoadedThread>>));
        let outcome_slot = Arc::clone(&outcome);

        let connection_result = Client
            .v1()
            .name("t2code")
            .on_receive_notification(
                async move |notification: SessionNotification, _cx| {
                    if notification.session_id == filter_session_id {
                        replayed_handler
                            .lock()
                            .expect("replay lock poisoned")
                            .push(notification.update);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(transport, async move |connection| {
                let result = async {
                    let initialize =
                        initialize_connection(&connection, display_name, client_meta).await?;
                    if !initialize.agent_capabilities.load_session {
                        if initialize
                            .agent_capabilities
                            .session_capabilities
                            .resume
                            .is_some()
                        {
                            return Ok(LoadedThread::default());
                        }
                        bail!("{display_name} does not support loading session history");
                    }

                    let load_response = match send_request_raw(
                        &connection,
                        LoadSessionRequest::new(target_session_id.clone(), cwd),
                        REQUEST_TIMEOUT,
                        || format!("{display_name} session loading timed out"),
                    )
                    .await?
                    {
                        Ok(response) => response,
                        Err(error)
                            if is_turnless
                                && (is_not_found(&error) || !is_fatal_session_error(&error)) =>
                        {
                            return Ok(LoadedThread::default());
                        }
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("could not load {display_name} session"));
                        }
                    };

                    if let Some(options) = load_response.config_options {
                        model_cache
                            .lock()
                            .expect("model_cache lock poisoned")
                            .record_session(
                                target_session_id.0.as_ref(),
                                &options,
                                &ModelSettings::default(),
                            );
                    }

                    close_session_if_supported(&connection, &initialize, target_session_id).await;

                    let updates =
                        std::mem::take(&mut *replayed.lock().expect("replay lock poisoned"));
                    let mut reducer = UpdateReducer::default();
                    for prefix in &hidden_tool_call_id_prefixes {
                        reducer.hide_tool_call_id_prefix(prefix.clone());
                    }
                    let mut messages = Vec::new();
                    for update in updates {
                        reducer.apply_replay(update, &mut messages);
                    }
                    reducer.finish_replay(&mut messages);
                    Ok(LoadedThread {
                        messages,
                        context_usage: reducer.context_usage,
                        title: reducer.title,
                        active_turn: false,
                    })
                }
                .await;
                *outcome_slot.lock().expect("outcome lock poisoned") = Some(result);
                Ok(())
            })
            .await;

        let result = if let Some(result) = outcome.lock().expect("outcome lock poisoned").take() {
            result
        } else {
            Err(connection_result
                .err()
                .map(anyhow::Error::from)
                .unwrap_or_else(|| {
                    anyhow::anyhow!("{display_name} closed while loading session history")
                }))
        };

        result.map_err(|error| error::normalize(error).into())
    }

    async fn open_session(&self, working_dir: &Path, thread_id: &str) -> Result<SessionHandle> {
        if !self.is_installed() {
            return Err(HarnessError::NotInstalled.into());
        }
        let cwd = resolve_cwd(working_dir).map_err(error::normalize)?;
        let transport = self.transport();
        let context = run::SessionContext {
            display_name: self.display_name,
            client_meta: self.client_meta.clone(),
            permission_modes: self.permission_modes,
            session_configs: self.session_configs.clone(),
            elicitation_hooks: self.elicitation_hooks,
            pending_first_turn: Arc::clone(&self.pending_first_turn),
            model_cache: Arc::clone(&self.model_cache),
            next_run_id: Arc::clone(&self.next_run_id),
            hidden_tool_call_id_prefixes: self.hidden_tool_call_id_prefixes.clone(),
        };
        Ok(run::spawn_session(
            transport,
            context,
            cwd,
            thread_id.to_owned(),
        ))
    }

    async fn shutdown(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::{
        Channel, DynConnectTo, Error, ErrorCode,
        schema::ProtocolVersion,
        v1::schema::{
            AgentCapabilities, ArchiveSessionResponse, CancelNotification, CloseSessionRequest,
            CloseSessionResponse, ContentBlock, ContentChunk, CreateElicitationRequest,
            CreateElicitationResponse, Diff, ElicitationAction as AcpElicitationAction,
            ElicitationCapabilities, ElicitationContentValue, ElicitationFormMode,
            ElicitationPropertySchema, ElicitationSchema, ElicitationSessionScope,
            ElicitationUrlMode, EnumOption, ForkSessionRequest, ForkSessionResponse,
            InitializeRequest, ListSessionsResponse, LoadSessionResponse, NewSessionResponse,
            PermissionOption, PermissionOptionId, PermissionOptionKind, PromptCapabilities,
            PromptRequest, PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
            ResumeSessionRequest, ResumeSessionResponse, SelectedPermissionOutcome,
            SessionArchiveCapabilities, SessionCapabilities, SessionCloseCapabilities,
            SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
            SessionForkCapabilities, SessionInfo, SessionListCapabilities,
            SessionOptionsCapabilities, SessionOptionsResponse, SessionResumeCapabilities,
            SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason,
            StringPropertySchema, TextContent, ToolCall, ToolCallContent, ToolCallStatus,
            ToolCallUpdate, ToolCallUpdateFields, ToolKind,
        },
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use t2code_harness::{
        ActivityStatus, AgentActivityKind, AgentStatus, ApprovalDecision, FileChangeKind,
        HarnessError, PromptInput, RunEvent, RunOutcome, ThreadMessageContent,
    };

    fn sample_config_options(model: &str, effort: &str, mode: &str) -> Vec<SessionConfigOption> {
        vec![
            SessionConfigOption::select(
                "model",
                "Model",
                model.to_owned(),
                vec![
                    SessionConfigSelectOption::new("model-a", "Model A"),
                    SessionConfigSelectOption::new("model-b", "Model B"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning_effort",
                "Reasoning effort",
                effort.to_owned(),
                vec![
                    SessionConfigSelectOption::new("low", "Low").description("Fast"),
                    SessionConfigSelectOption::new("high", "High").description("Thorough"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
            SessionConfigOption::select(
                "mode",
                "Mode",
                mode.to_owned(),
                vec![
                    SessionConfigSelectOption::new("agent", "Auto"),
                    SessionConfigSelectOption::new("read-only", "Read-only"),
                    SessionConfigSelectOption::new("full-access", "Full access"),
                ],
            )
            .category(SessionConfigOptionCategory::Mode),
        ]
    }

    #[derive(Default)]
    struct StartupGate {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl StartupGate {
        async fn wait(&self) {
            self.started.notify_one();
            self.release.notified().await;
        }
    }

    fn air_session_index_client_meta() -> Meta {
        [(
            "jetbrains".to_owned(),
            json!({
                "air": {
                    "version": 1,
                    "capabilities": ["sessionIndex"]
                }
            }),
        )]
        .into_iter()
        .collect()
    }

    #[derive(Clone, Default)]
    struct MockAgentState {
        reject_first_model_update: bool,
        supports_list: bool,
        supports_options: bool,
        supports_archive: bool,
        supports_air_archive: bool,
        supports_load: bool,
        supports_resume: bool,
        supports_close: bool,
        supports_fork: bool,
        supports_images: bool,
        steering_outcome: Option<&'static str>,
        steers: Arc<Mutex<Vec<serde_json::Value>>>,
        repeat_list_cursor: bool,
        resume_not_found: bool,
        resume_internal_no_rollout: bool,
        archive_not_found: bool,
        request_permission: bool,
        allow_always_permission: bool,
        request_form_elicitation: bool,
        request_url_elicitation: bool,
        client_elicitation_caps: Arc<Mutex<Option<ElicitationCapabilities>>>,
        elicitation_responses: Arc<Mutex<Vec<CreateElicitationResponse>>>,
        cancel_on_permission_deny: bool,
        block_prompt_until_cancel: bool,
        omit_message_ids: bool,
        set_config_calls: Arc<Mutex<Vec<(String, String)>>>,
        archived_sessions: Arc<Mutex<Vec<String>>>,
        extended_archived_sessions: Arc<Mutex<Vec<String>>>,
        received_air_session_index: Arc<Mutex<bool>>,
        closed_sessions: Arc<Mutex<Vec<String>>>,
        resumed_sessions: Arc<Mutex<Vec<String>>>,
        open_sessions: Arc<Mutex<Vec<String>>>,
        forked_sessions: Arc<Mutex<Vec<String>>>,
        fork_requires_open_session: bool,
        permission_outcomes: Arc<Mutex<Vec<RequestPermissionOutcome>>>,
        cancelled: Arc<AtomicBool>,
        prompt_count: Arc<AtomicUsize>,
        connection_count: Arc<AtomicUsize>,
        post_turn_update_trigger: Option<Arc<tokio::sync::Notify>>,
        initialize_gate: Option<Arc<StartupGate>>,
        fail_initialize: bool,
        resume_gate: Option<Arc<StartupGate>>,
    }

    impl MockAgentState {
        fn full() -> Self {
            Self {
                supports_list: true,
                supports_options: true,
                supports_archive: true,
                supports_load: true,
                supports_resume: true,
                supports_close: true,
                supports_fork: true,
                supports_images: true,
                ..Self::default()
            }
        }

        fn harness(&self) -> AcpHarness {
            let state = self.clone();
            AcpHarness::new("mock-acp")
                .identity("mock", "MockACP")
                .with_transport(move || spawn_mock_agent(state.clone()))
        }
    }

    fn spawn_mock_agent(state: MockAgentState) -> DynConnectTo<Client> {
        state.connection_count.fetch_add(1, Ordering::SeqCst);
        let (client_channel, agent_channel) = Channel::duplex();
        tokio::spawn(async move {
            let current_model = Arc::new(Mutex::new("model-a".to_owned()));
            let current_effort = Arc::new(Mutex::new("low".to_owned()));
            let current_mode = Arc::new(Mutex::new("agent".to_owned()));
            let cancel_notify = Arc::new(tokio::sync::Notify::new());

            let init_state = state.clone();
            let list_state = state.clone();
            let options_state = state.clone();
            let new_state = state.clone();
            let fork_state = state.clone();
            let new_model = Arc::clone(&current_model);
            let new_effort = Arc::clone(&current_effort);
            let new_mode = Arc::clone(&current_mode);
            let set_state = state.clone();
            let set_model = Arc::clone(&current_model);
            let set_effort = Arc::clone(&current_effort);
            let set_mode = Arc::clone(&current_mode);
            let archive_state = state.clone();
            let extension_archive_state = state.clone();
            let close_state = state.clone();
            let resume_state = state.clone();
            let resume_model = Arc::clone(&current_model);
            let resume_effort = Arc::clone(&current_effort);
            let resume_mode = Arc::clone(&current_mode);
            let load_model = Arc::clone(&current_model);
            let load_effort = Arc::clone(&current_effort);
            let load_mode = Arc::clone(&current_mode);
            let prompt_state = state.clone();
            let steer_state = state.clone();
            let prompt_cancel = Arc::clone(&cancel_notify);
            let cancel_state = state.clone();
            let cancel_trigger = Arc::clone(&cancel_notify);

            let _ = Agent
                .v1()
                .on_receive_request(
                    async move |req: InitializeRequest, responder, _cx| {
                        *init_state.client_elicitation_caps.lock().unwrap() =
                            req.client_capabilities.elicitation.clone();
                        if let Some(gate) = &init_state.initialize_gate {
                            gate.wait().await;
                        }
                        if init_state.fail_initialize {
                            return responder.respond_with_error(Error::new(
                                ErrorCode::INTERNAL_ERROR,
                                "initialize failed",
                            ));
                        }
                        let air_capabilities = req
                            .client_capabilities
                            .meta
                            .as_ref()
                            .and_then(|meta| meta.get("jetbrains"))
                            .and_then(|jetbrains| jetbrains.get("air"))
                            .and_then(|air| air.get("capabilities"))
                            .and_then(serde_json::Value::as_array);
                        let supports_session_index = air_capabilities.is_some_and(|capabilities| {
                            capabilities
                                .iter()
                                .any(|capability| capability.as_str() == Some("sessionIndex"))
                        });
                        *init_state.received_air_session_index.lock().unwrap() =
                            supports_session_index;
                        let mut session_caps = SessionCapabilities::new();
                        if init_state.supports_list {
                            session_caps = session_caps.list(SessionListCapabilities::new());
                        }
                        if init_state.supports_options {
                            session_caps = session_caps.options(SessionOptionsCapabilities::new());
                        }
                        if init_state.supports_archive {
                            session_caps = session_caps.archive(SessionArchiveCapabilities::new());
                        }
                        if init_state.supports_resume {
                            session_caps = session_caps.resume(SessionResumeCapabilities::new());
                        }
                        if init_state.supports_close {
                            session_caps = session_caps.close(SessionCloseCapabilities::new());
                        }
                        if init_state.supports_fork {
                            session_caps = session_caps.fork(SessionForkCapabilities::new());
                        }
                        let caps = AgentCapabilities::new()
                            .load_session(init_state.supports_load)
                            .prompt_capabilities(
                                PromptCapabilities::new().image(init_state.supports_images),
                            )
                            .session_capabilities(session_caps);
                        let mut response = InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(caps);
                        if init_state.supports_air_archive && supports_session_index {
                            response.meta = Some([(
                                "jetbrains".into(),
                                json!({
                                    "air": {
                                        "capabilities": ["sessionIndex", "sessionArchive"]
                                    }
                                }),
                            )].into_iter().collect());
                        }
                        if init_state.steering_outcome.is_some() {
                            let mut meta = response.meta.take().unwrap_or_default();
                            meta.insert("steering".into(), json!({"supported": true}));
                            response.meta = Some(meta);
                        }
                        responder.respond(response)
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ListSessionsRequest, responder, _cx| {
                        if req.cursor.is_none() {
                            let response = ListSessionsResponse::new(vec![
                                SessionInfo::new("sess-1", "/work/alpha").title("First chat")
                                    .updated_at("1970-01-01T08:00:00.500+08:00"),
                            ])
                            .next_cursor("page-2");
                            responder.respond(response)
                        } else if list_state.repeat_list_cursor {
                            responder.respond(
                                ListSessionsResponse::new(Vec::new()).next_cursor("page-2"),
                            )
                        } else {
                            responder.respond(ListSessionsResponse::new(vec![SessionInfo::new(
                                "sess-2",
                                "/work/beta",
                            ).updated_at("invalid")]))
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: SessionOptionsRequest, responder, _cx| {
                        let _ = &options_state;
                        responder.respond(
                            SessionOptionsResponse::new()
                                .config_options(sample_config_options("model-a", "low", "agent")),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, _cx| {
                        new_state
                            .open_sessions
                            .lock()
                            .unwrap()
                            .push("sess-new".to_owned());
                        let model = new_model.lock().unwrap().clone();
                        let effort = new_effort.lock().unwrap().clone();
                        let mode = new_mode.lock().unwrap().clone();
                        responder.respond(
                            NewSessionResponse::new("sess-new")
                                .config_options(sample_config_options(&model, &effort, &mode)),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SetSessionConfigOptionRequest, responder, _cx| {
                        let id = req.config_id.to_string();
                        let value = req
                            .value
                            .as_value_id()
                            .map(ToString::to_string)
                            .unwrap_or_default();
                        set_state
                            .set_config_calls
                            .lock()
                            .unwrap()
                            .push((id.clone(), value.clone()));
                        if id == "model" {
                            if set_state.reject_first_model_update
                                && set_state.set_config_calls.lock().unwrap().len() == 1
                            {
                                return responder.respond_with_error(Error::new(
                                    ErrorCode::INVALID_PARAMS,
                                    "try again",
                                ));
                            }
                            *set_model.lock().unwrap() = value;
                        } else if id == "reasoning_effort" {
                            *set_effort.lock().unwrap() = value;
                        } else if id == "mode" {
                            *set_mode.lock().unwrap() = value;
                        }
                        let model = set_model.lock().unwrap().clone();
                        let effort = set_effort.lock().unwrap().clone();
                        let mode = set_mode.lock().unwrap().clone();
                        responder.respond(SetSessionConfigOptionResponse::new(
                            sample_config_options(&model, &effort, &mode),
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ArchiveSessionRequest, responder, _cx| {
                        if archive_state.archive_not_found {
                            return responder.respond_with_error(Error::new(
                                ErrorCode::RESOURCE_NOT_FOUND,
                                "not found",
                            ));
                        }
                        archive_state
                            .archived_sessions
                            .lock()
                            .unwrap()
                            .push(req.session_id.to_string());
                        responder.respond(ArchiveSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: CloseSessionRequest, responder, _cx| {
                        close_state
                            .closed_sessions
                            .lock()
                            .unwrap()
                            .push(req.session_id.to_string());
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ResumeSessionRequest, responder, _cx| {
                        if let Some(gate) = &resume_state.resume_gate {
                            gate.wait().await;
                        }
                        if resume_state.resume_not_found {
                            return responder.respond_with_error(Error::new(
                                ErrorCode::RESOURCE_NOT_FOUND,
                                "session not found",
                            ));
                        }
                        if resume_state.resume_internal_no_rollout {
                            return responder.respond_with_error(Error::internal_error().data(
                                json!({
                                    "details": format!("no rollout found for thread id {}", req.session_id)
                                }),
                            ));
                        }
                        resume_state
                            .resumed_sessions
                            .lock()
                            .unwrap()
                            .push(req.session_id.to_string());
                        resume_state
                            .open_sessions
                            .lock()
                            .unwrap()
                            .push(req.session_id.to_string());
                        let model = resume_model.lock().unwrap().clone();
                        let effort = resume_effort.lock().unwrap().clone();
                        let mode = resume_mode.lock().unwrap().clone();
                        responder.respond(
                            ResumeSessionResponse::new()
                                .config_options(sample_config_options(&model, &effort, &mode)),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ForkSessionRequest, responder, _cx| {
                        let session_id = req.session_id.to_string();
                        if fork_state.fork_requires_open_session
                            && !fork_state
                                .open_sessions
                                .lock()
                                .unwrap()
                                .contains(&session_id)
                        {
                            return responder.respond_with_error(Error::new(
                                ErrorCode::INVALID_PARAMS,
                                format!("Session not found: {session_id}"),
                            ));
                        }
                        fork_state.forked_sessions.lock().unwrap().push(session_id);
                        responder.respond(ForkSessionResponse::new("sess-forked"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: LoadSessionRequest, responder, cx| {
                        cx.send_notification(SessionNotification::new(
                            req.session_id.clone(),
                            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                                TextContent::new("Saved prompt"),
                            ))),
                        ))?;
                        cx.send_notification(SessionNotification::new(
                            req.session_id.clone(),
                            SessionUpdate::AgentMessageChunk(
                                ContentChunk::new(ContentBlock::Text(TextContent::new(
                                    "Saved reply",
                                )))
                                .message_id("reply-1"),
                            ),
                        ))?;
                        let model = load_model.lock().unwrap().clone();
                        let effort = load_effort.lock().unwrap().clone();
                        let mode = load_mode.lock().unwrap().clone();
                        responder.respond(
                            LoadSessionResponse::new()
                                .config_options(sample_config_options(&model, &effort, &mode)),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    async move |_notif: CancelNotification, _cx| {
                        cancel_state.cancelled.store(true, Ordering::SeqCst);
                        cancel_trigger.notify_one();
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest, responder, cx| {
                        prompt_state.prompt_count.fetch_add(1, Ordering::SeqCst);
                        let state = prompt_state.clone();
                        let cancel_notify = Arc::clone(&prompt_cancel);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                                    ContentBlock::Text(TextContent::new("Weighing options.")),
                                )),
                            ))?;

                            let mut chunk = ContentChunk::new(ContentBlock::Text(
                                TextContent::new("Working on it."),
                            ));
                            if !state.omit_message_ids {
                                chunk = chunk.message_id("msg-1");
                            }
                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::AgentMessageChunk(chunk),
                            ))?;

                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::ToolCall(
                                    ToolCall::new("tool-1", "Run tests")
                                        .kind(ToolKind::Execute)
                                        .status(ToolCallStatus::InProgress)
                                        .raw_input(json!({"command": "cargo test"})),
                                ),
                            ))?;

                            if state.request_permission {
                                let mut options = vec![PermissionOption::new(
                                    "allow",
                                    "Allow once",
                                    PermissionOptionKind::AllowOnce,
                                )];
                                if state.allow_always_permission {
                                    options.push(PermissionOption::new(
                                        "allow-always",
                                        "Always allow",
                                        PermissionOptionKind::AllowAlways,
                                    ));
                                }
                                options.push(PermissionOption::new(
                                    "deny",
                                    "Reject once",
                                    PermissionOptionKind::RejectOnce,
                                ));
                                let perm_response = connection
                                    .send_request(RequestPermissionRequest::new(
                                        req.session_id.clone(),
                                        ToolCallUpdate::new("tool-1", ToolCallUpdateFields::new()),
                                        options,
                                    ))
                                    .block_task()
                                    .await?;
                                let denied = matches!(
                                    &perm_response.outcome,
                                    RequestPermissionOutcome::Selected(selected)
                                        if selected.option_id.0.as_ref() == "deny"
                                );
                                state
                                    .permission_outcomes
                                    .lock()
                                    .unwrap()
                                    .push(perm_response.outcome);
                                if denied && state.cancel_on_permission_deny {
                                    return responder
                                        .respond(PromptResponse::new(StopReason::Cancelled));
                                }
                            }

                            if state.request_form_elicitation {
                                let mut schema = ElicitationSchema::new().title("Deploy target");
                                schema.properties.insert(
                                    "env".to_owned(),
                                    ElicitationPropertySchema::String(
                                        StringPropertySchema::new().one_of(vec![
                                            EnumOption::new("staging", "Staging"),
                                            EnumOption::new("prod", "Production"),
                                        ]),
                                    ),
                                );
                                schema.required = Some(vec!["env".to_owned()]);
                                let request = CreateElicitationRequest::new(
                                    ElicitationFormMode::new(
                                        ElicitationSessionScope::new(req.session_id.clone()),
                                        schema,
                                    ),
                                    "Choose an environment",
                                );
                                let response = connection.send_request(request)
                                    .block_task()
                                    .await?;
                                state
                                    .elicitation_responses
                                    .lock()
                                    .unwrap()
                                    .push(response);
                            }

                            if state.request_url_elicitation {
                                let response = connection
                                    .send_request(CreateElicitationRequest::new(
                                        ElicitationUrlMode::new(
                                            ElicitationSessionScope::new(req.session_id.clone()),
                                            "url-elicit-1",
                                            "https://example.com/oauth",
                                        ),
                                        "Authorize in browser",
                                    ))
                                    .block_task()
                                    .await?;
                                state
                                    .elicitation_responses
                                    .lock()
                                    .unwrap()
                                    .push(response);
                            }

                            if state.block_prompt_until_cancel {
                                if !state.cancelled.load(Ordering::SeqCst) {
                                    cancel_notify.notified().await;
                                }
                                return responder
                                    .respond(PromptResponse::new(StopReason::Cancelled));
                            }

                            if let Some(trigger) = state.post_turn_update_trigger.clone() {
                                let bg_connection = connection.clone();
                                let bg_session_id = req.session_id.clone();
                                let bg_state = state.clone();
                                tokio::spawn(async move {
                                    let (status, output) = tokio::select! {
                                        _ = trigger.notified() => (
                                            ToolCallStatus::Completed,
                                            json!({"output": "bg done", "exitCode": 0}),
                                        ),
                                        _ = cancel_notify.notified() => (
                                            ToolCallStatus::Failed,
                                            json!({"output": "bg cancelled"}),
                                        ),
                                    };
                                    let _ = bg_connection.send_notification(
                                        SessionNotification::new(
                                            bg_session_id.clone(),
                                            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                                "tool-1",
                                                ToolCallUpdateFields::new()
                                                    .status(status)
                                                    .raw_output(output),
                                            )),
                                        ),
                                    );
                                    if status == ToolCallStatus::Failed {
                                        return;
                                    }
                                    let mut bg_chunk = ContentChunk::new(ContentBlock::Text(
                                        TextContent::new("Background task finished."),
                                    ));
                                    if !bg_state.omit_message_ids {
                                        bg_chunk = bg_chunk.message_id("bg-msg-1");
                                    }
                                    let _ = bg_connection.send_notification(
                                        SessionNotification::new(
                                            bg_session_id,
                                            SessionUpdate::AgentMessageChunk(bg_chunk),
                                        ),
                                    );
                                });
                                return responder.respond(PromptResponse::new(StopReason::EndTurn));
                            }

                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                                    "tool-1",
                                    ToolCallUpdateFields::new()
                                        .status(ToolCallStatus::Completed)
                                        .raw_output(json!({"output": "passed", "exitCode": 0})),
                                )),
                            ))?;
                            connection.send_notification(SessionNotification::new(
                                req.session_id.clone(),
                                SessionUpdate::ToolCall(
                                    ToolCall::new("edit-1", "Update lib.rs")
                                        .kind(ToolKind::Edit)
                                        .status(ToolCallStatus::Completed)
                                        .content(vec![ToolCallContent::Diff(
                                            Diff::new("src/lib.rs", "new\n").old_text("old\n"),
                                        )]),
                                ),
                            ))?;
                            responder.respond(PromptResponse::new(StopReason::EndTurn))
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: agent_client_protocol::UntypedMessage, responder, _cx| {
                        match req.method() {
                            "_session/archive" => {
                                let Some(session_id) = req
                                    .params
                                    .get("sessionId")
                                    .and_then(serde_json::Value::as_str)
                                else {
                                    return responder.respond_with_error(Error::new(
                                        ErrorCode::INVALID_PARAMS,
                                        "sessionId is required",
                                    ));
                                };
                                extension_archive_state
                                    .extended_archived_sessions
                                    .lock()
                                    .unwrap()
                                    .push(session_id.to_owned());
                                responder.respond(json!({}))
                            }
                            "_session/steering" => {
                                steer_state.steers.lock().unwrap().push(req.params);
                                responder.respond(
                                    json!({"outcome": steer_state.steering_outcome}),
                                )
                            }
                            _ => responder.respond_with_error(Error::new(
                                ErrorCode::METHOD_NOT_FOUND,
                                "method not found",
                            )),
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_channel)
                .await;
        });

        DynConnectTo::new(client_channel)
    }

    #[test]
    fn builds_agent_process_configuration() {
        let harness = AcpHarness::new("my-agent")
            .identity("custom", "Custom")
            .arg("--acp")
            .args(["--mode", "stdio"])
            .env("AGENT_LOG", "warn");
        assert_eq!(harness.id(), "custom");
        assert_eq!(harness.display_name(), "Custom");
        assert_eq!(harness.config().command(), Path::new("my-agent"));
        assert_eq!(harness.config().arguments(), &["--acp", "--mode", "stdio"]);
        assert_eq!(
            harness
                .config()
                .environment()
                .get("AGENT_LOG")
                .map(String::as_str),
            Some("warn")
        );
    }

    #[tokio::test]
    async fn lists_paginated_threads_and_rejects_repeated_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let harness = MockAgentState::full().harness();
        let threads = harness.list_threads(dir.path()).await.unwrap();
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].id, "sess-1");
        assert_eq!(threads[0].name.as_deref(), Some("First chat"));
        assert_eq!(
            threads[0].updated_at,
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(500))
        );
        assert_eq!(threads[1].updated_at, None);
        assert_eq!(threads[0].working_dir, Some(PathBuf::from("/work/alpha")));
        assert_eq!(threads[0].model.as_deref(), Some("Model A"));
        assert_eq!(threads[0].reasoning_effort.as_deref(), Some("low"));
        assert_eq!(threads[1].id, "sess-2");
        assert_eq!(threads[1].name, None);
        assert_eq!(threads[1].model.as_deref(), Some("Model A"));
        assert_eq!(threads[1].reasoning_effort.as_deref(), Some("low"));

        let no_options = MockAgentState {
            supports_options: false,
            ..MockAgentState::full()
        }
        .harness();
        let fallback_threads = no_options.list_threads(dir.path()).await.unwrap();
        assert_eq!(fallback_threads[0].model.as_deref(), Some("Model A"));
        assert_eq!(fallback_threads[0].reasoning_effort.as_deref(), Some("low"));

        let repeated = MockAgentState {
            repeat_list_cursor: true,
            ..MockAgentState::full()
        }
        .harness();
        assert!(repeated.list_threads(dir.path()).await.is_err());

        let no_list = MockAgentState {
            supports_list: false,
            ..MockAgentState::full()
        }
        .harness();
        assert!(no_list.list_threads(dir.path()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lists_models_via_session_options_or_new_session_fallback() {
        let dir = tempfile::tempdir().unwrap();
        for supports_options in [true, false] {
            let state = MockAgentState {
                supports_options,
                ..MockAgentState::full()
            };
            let catalog = state.harness().list_models(dir.path()).await.unwrap();
            assert_eq!(catalog.models.len(), 2);
            assert_eq!(catalog.default_settings.model.as_deref(), Some("model-a"));
            assert_eq!(
                catalog.default_settings.reasoning_effort.as_deref(),
                Some("low")
            );
            if !supports_options {
                assert_eq!(
                    state.closed_sessions.lock().unwrap().as_slice(),
                    &["sess-new"]
                );
            }
        }
    }

    #[tokio::test]
    async fn creates_thread_and_applies_selected_model_settings() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState::full();
        let thread = state
            .harness()
            .create_thread(
                dir.path(),
                &ModelSettings {
                    model: Some("model-b".to_owned()),
                    reasoning_effort: Some("high".to_owned()),
                },
                PermissionMode::Auto,
            )
            .await
            .unwrap();

        assert_eq!(thread.id, "sess-new");
        assert_eq!(thread.model.as_deref(), Some("Model B"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(thread.working_dir.as_deref(), Some(dir.path()));
        assert_eq!(
            *state.set_config_calls.lock().unwrap(),
            vec![
                ("model".to_owned(), "model-b".to_owned()),
                ("reasoning_effort".to_owned(), "high".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn archives_sessions_and_ignores_missing_sessions() {
        let dir = tempfile::tempdir().unwrap();

        let archive_state = MockAgentState::full();
        let archive_harness = archive_state.harness();
        Harness::archive_thread(&archive_harness, dir.path(), "sess-1")
            .await
            .unwrap();
        assert_eq!(
            archive_state.archived_sessions.lock().unwrap().as_slice(),
            &["sess-1"]
        );

        let missing_state = MockAgentState {
            archive_not_found: true,
            ..MockAgentState::full()
        };
        let missing_harness = missing_state.harness();
        Harness::archive_thread(&missing_harness, dir.path(), "missing")
            .await
            .unwrap();
        assert!(missing_state.archived_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn archive_thread_uses_standard_route_without_extension_support() {
        let state = MockAgentState {
            supports_air_archive: false,
            ..MockAgentState::full()
        };
        let harness = state
            .harness()
            .with_client_meta(air_session_index_client_meta());
        Harness::archive_thread(&harness, Path::new("."), "sess-1")
            .await
            .unwrap();
        assert_eq!(
            state.archived_sessions.lock().unwrap().as_slice(),
            &["sess-1"]
        );
        assert!(state.extended_archived_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn archive_thread_reports_unsupported_when_neither_route_is_available() {
        let state = MockAgentState {
            supports_archive: false,
            supports_air_archive: false,
            ..MockAgentState::full()
        };
        let harness = state
            .harness()
            .with_client_meta(air_session_index_client_meta());

        let error = Harness::archive_thread(&harness, Path::new("."), "sess-1")
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("does not support archiving sessions")
        );
        assert!(state.archived_sessions.lock().unwrap().is_empty());
        assert!(state.extended_archived_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn archive_thread_prefers_extended_route_when_available() {
        let state = MockAgentState {
            supports_air_archive: true,
            ..MockAgentState::full()
        };

        let harness = state
            .harness()
            .with_client_meta(air_session_index_client_meta());
        Harness::archive_thread(&harness, Path::new("."), "codex-session")
            .await
            .unwrap();

        assert!(*state.received_air_session_index.lock().unwrap());
        assert_eq!(
            state.extended_archived_sessions.lock().unwrap().as_slice(),
            &["codex-session"]
        );

        let standard_state = MockAgentState::full();
        let standard_harness = standard_state
            .harness()
            .with_client_meta(air_session_index_client_meta());
        Harness::archive_thread(&standard_harness, Path::new("."), "standard-session")
            .await
            .unwrap();
        assert_eq!(
            standard_state.archived_sessions.lock().unwrap().as_slice(),
            &["standard-session"]
        );
        assert!(
            standard_state
                .extended_archived_sessions
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn loads_replayed_thread_history_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let harness = MockAgentState::full().harness();
        let loaded_thread = harness.load_thread(dir.path(), "sess-1").await.unwrap();

        assert_eq!(loaded_thread.messages.len(), 2);
        assert_eq!(
            loaded_thread.messages[0].content,
            ThreadMessageContent::User {
                text: "Saved prompt".to_owned(),
                images: Vec::new(),
            }
        );
        assert_eq!(
            loaded_thread.messages[1].content,
            ThreadMessageContent::Assistant {
                text: "Saved reply".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn failed_model_update_is_retried_on_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            reject_first_model_update: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut session = harness.open_session(dir.path(), "sess-1").await.unwrap();
        let input = PromptInput {
            prompt: "Hello".to_owned(),
            images: Vec::new(),
            model_settings: ModelSettings {
                model: Some("model-b".to_owned()),
                reasoning_effort: None,
            },
            permission_mode: PermissionMode::Auto,
        };
        for should_succeed in [false, true] {
            session.send_prompt(input.clone()).await.unwrap();
            loop {
                let event = session.next_event().await.expect("turn reports an outcome");
                if let RunEvent::Finished(outcome) = event {
                    assert_eq!(matches!(outcome, RunOutcome::Succeeded), should_succeed);
                    break;
                }
            }
        }
        assert_eq!(
            *state.set_config_calls.lock().unwrap(),
            vec![("model".to_owned(), "model-b".to_owned()); 2],
        );
        session.close().await;
    }

    async fn open_and_send(
        harness: &AcpHarness,
        working_dir: &Path,
        thread_id: &str,
        prompt: &str,
        images: Vec<t2code_harness::PromptImage>,
        model_settings: ModelSettings,
    ) -> SessionHandle {
        let session = harness.open_session(working_dir, thread_id).await.unwrap();
        session
            .send_prompt(PromptInput {
                prompt: prompt.to_owned(),
                images,
                model_settings,
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();
        session
    }

    #[tokio::test]
    async fn steering_only_injects_into_the_running_prompt() {
        for outcome in [
            Some("injected"),
            Some("promptRequired"),
            Some("failed"),
            None,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = MockAgentState {
                steering_outcome: outcome,
                block_prompt_until_cancel: true,
                ..MockAgentState::full()
            };
            let mut handle = open_and_send(
                &state.harness(),
                dir.path(),
                "sess-1",
                "Work",
                vec![],
                ModelSettings::default(),
            )
            .await;
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let mut confirmed = false;
                while let Some(event) = handle.next_event().await {
                    match event {
                        RunEvent::AssistantTextDelta { .. } => {
                            handle
                                .steer(
                                    "fu".into(),
                                    "Look".into(),
                                    vec![t2code_harness::PromptImage {
                                        mime_type: "image/png".into(),
                                        data: b"png".to_vec().into(),
                                    }],
                                )
                                .unwrap();
                        }
                        RunEvent::SteerAccepted { id, text } => {
                            assert_eq!(outcome, Some("injected"));
                            assert_eq!(id, "fu");
                            assert_eq!(text, "Look");
                            confirmed = true;
                            handle.cancel_turn();
                        }
                        RunEvent::SteerRejected { id, error } => {
                            assert_ne!(outcome, Some("injected"), "{error}");
                            assert_eq!(id, "fu");
                            confirmed = true;
                            handle.cancel_turn();
                        }
                        RunEvent::Finished(result) => {
                            assert_eq!(result, RunOutcome::Cancelled);
                            assert!(confirmed);
                            return;
                        }
                        _ => {}
                    }
                }
                panic!("session closed before cancellation");
            })
            .await
            .unwrap();
            assert_eq!(state.prompt_count.load(Ordering::SeqCst), 1);
            let steers = state.steers.lock().unwrap();
            if outcome.is_some() {
                assert_eq!(
                    steers.as_slice(),
                    &[json!({
                        "sessionId": "sess-1",
                        "prompt": [
                            {"type": "text", "text": "Look"},
                            {"type": "image", "mimeType": "image/png", "data": "cG5n"}
                        ],
                        "_meta": {"steering": {"idleBehavior": "promptRequired"}}
                    })]
                );
            } else {
                assert!(steers.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn runs_prompt_through_streaming_approvals_file_changes_and_steer_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_permission: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Run tests",
            Vec::new(),
            ModelSettings {
                model: Some("model-b".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            },
        )
        .await;

        handle
            .steer("fu-1".to_owned(), "One more thing".to_owned(), Vec::new())
            .unwrap();

        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            if let RunEvent::ApprovalRequired(request) = &event {
                assert_eq!(request.description, "$ cargo test");
                assert!(!request.can_allow_for_session);
                handle
                    .respond(request.id.clone(), ApprovalDecision::Allow)
                    .await
                    .unwrap();
            }
            let done = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if done {
                break;
            }
        }

        assert!(
            events
                .iter()
                .any(|event| matches!(event, RunEvent::Status(AgentStatus::Starting)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RunEvent::Status(AgentStatus::Working)))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::AssistantTextDelta { item_id, delta }
                if item_id.as_str() == "msg-1" && delta == "Working on it."
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::Activity { activity, .. }
                if activity.status == Some(ActivityStatus::Completed)
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::Thinking { text } if text == "Weighing options."
                    )
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::Activity { item_id, activity }
                if item_id.as_str() == "tool-1"
                    && activity.status == Some(ActivityStatus::Completed)
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::CommandExecution {
                            command,
                            output: Some(output),
                            exit_code: Some(0),
                            ..
                        } if command == "cargo test" && output == "passed"
                    )
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::Activity { item_id, activity }
                if item_id.as_str() == "edit-1:file:src/lib.rs"
                    && matches!(
                        &activity.kind,
                        AgentActivityKind::FileChange { changes }
                            if matches!(
                                changes.as_slice(),
                                [change] if change.kind == FileChangeKind::Modified && change.diff == "-old\n+new"
                            )
                    )
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::SteerRejected { id, error: HarnessError::Other(_) } if id == "fu-1"
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Succeeded))
        ));
        assert_eq!(state.permission_outcomes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn falls_back_to_new_session_when_resume_reports_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            resume_not_found: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "turnless-thread",
            "Hello",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            let done = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if done {
                break;
            }
        }

        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::ThreadIdChanged(id) if id == "sess-new"
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Succeeded))
        ));
    }

    #[tokio::test]
    async fn cancels_active_turn_and_pending_permission_requests() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_permission: true,
            block_prompt_until_cancel: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Long task",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut approval_id = None;
        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            if let RunEvent::ApprovalRequired(request) = &event {
                approval_id = Some(request.id.clone());
                handle.cancel_turn();
            }
            let done = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if done {
                break;
            }
        }

        let approval_id = approval_id.expect("expected an approval request");
        let resolved_positions: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                matches!(event, RunEvent::ApprovalResolved { id } if id == &approval_id)
                    .then_some(index)
            })
            .collect();
        let finished_pos = events
            .iter()
            .position(|event| matches!(event, RunEvent::Finished(RunOutcome::Cancelled)))
            .expect("cancelling an active turn should emit Finished(Cancelled)");
        assert_eq!(resolved_positions.len(), 1);
        assert!(resolved_positions[0] < finished_pos);
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Cancelled))
        ));
        assert!(state.cancelled.load(Ordering::SeqCst));
        assert_eq!(
            state.permission_outcomes.lock().unwrap().as_slice(),
            &[RequestPermissionOutcome::Cancelled]
        );
    }

    #[tokio::test]
    async fn advertises_elicitation_capabilities_and_handles_form_and_url_elicitations() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_form_elicitation: true,
            request_url_elicitation: true,
            ..MockAgentState::full()
        };
        let mut handle = open_and_send(
            &state.harness(),
            dir.path(),
            "sess-1",
            "Deploy",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut seen_form = false;
        let mut seen_url = false;
        let mut finished = None;
        while let Some(event) = handle.next_event().await {
            match event {
                RunEvent::ElicitationRequired(request) => match &request.mode {
                    t2code_harness::ElicitationMode::Form(form) => {
                        seen_form = true;
                        assert_eq!(form.title.as_deref(), Some("Deploy target"));
                        let mut answers = std::collections::BTreeMap::new();
                        answers.insert(
                            "env".to_owned(),
                            t2code_harness::ElicitationValue::String("prod".to_owned()),
                        );
                        handle
                            .respond_elicitation(
                                request.id,
                                t2code_harness::ElicitationAction::Accept(answers),
                            )
                            .await
                            .unwrap();
                    }
                    t2code_harness::ElicitationMode::Url(url) => {
                        seen_url = true;
                        assert_eq!(url.url, "https://example.com/oauth");
                        handle
                            .respond_elicitation(
                                request.id,
                                t2code_harness::ElicitationAction::Accept(Default::default()),
                            )
                            .await
                            .unwrap();
                    }
                },
                RunEvent::UserMessage { .. } => {
                    panic!("standard ACP forms do not echo answers")
                }
                RunEvent::Finished(outcome) => {
                    finished = Some(outcome);
                    break;
                }
                _ => {}
            }
        }

        assert!(seen_form);
        assert!(seen_url);
        assert_eq!(finished, Some(RunOutcome::Succeeded));

        let caps = state
            .client_elicitation_caps
            .lock()
            .unwrap()
            .clone()
            .expect("elicitation capabilities advertised");
        assert!(caps.form.is_some());
        assert!(caps.url.is_some());

        let responses = state.elicitation_responses.lock().unwrap();
        assert_eq!(responses.len(), 2);
        let AcpElicitationAction::Accept(form_accept) = &responses[0].action else {
            panic!("expected form accept");
        };
        assert_eq!(
            form_accept.content.as_ref().and_then(|c| c.get("env")),
            Some(&ElicitationContentValue::String("prod".to_owned()))
        );
        assert!(matches!(
            responses[1].action,
            AcpElicitationAction::Accept(_)
        ));
    }

    #[tokio::test]
    async fn cancels_pending_elicitation_when_turn_is_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_form_elicitation: true,
            block_prompt_until_cancel: true,
            ..MockAgentState::full()
        };
        let mut handle = open_and_send(
            &state.harness(),
            dir.path(),
            "sess-1",
            "Deploy",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut finished = None;
        while let Some(event) = handle.next_event().await {
            if matches!(event, RunEvent::ElicitationRequired(_)) {
                handle.cancel_turn();
            }
            if let RunEvent::Finished(outcome) = event {
                finished = Some(outcome);
                break;
            }
        }

        assert_eq!(finished, Some(RunOutcome::Cancelled));
        let responses = state.elicitation_responses.lock().unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].action, AcpElicitationAction::Cancel);
    }

    #[tokio::test]
    async fn cancels_prompt_during_initialization_and_session_resume() {
        for initializing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let gate = Arc::new(StartupGate::default());
            let state = MockAgentState {
                initialize_gate: initializing.then(|| Arc::clone(&gate)),
                resume_gate: (!initializing).then(|| Arc::clone(&gate)),
                ..MockAgentState::full()
            };
            let harness = state.harness();

            timeout(std::time::Duration::from_secs(5), async {
                let mut handle = open_and_send(
                    &harness,
                    dir.path(),
                    "sess-1",
                    "Cancel during startup",
                    Vec::new(),
                    ModelSettings::default(),
                )
                .await;
                gate.started.notified().await;

                // A prompt that arrives while the session starts waits for it to open.
                handle
                    .send_prompt(PromptInput {
                        prompt: "Overlapping prompt".to_owned(),
                        images: Vec::new(),
                        model_settings: ModelSettings::default(),
                        permission_mode: PermissionMode::Auto,
                    })
                    .await
                    .unwrap();
                assert!(handle.cancel_turn());

                let mut outcomes = Vec::new();
                while let Some(event) = handle.next_event().await {
                    if let RunEvent::Finished(outcome) = event {
                        outcomes.push(outcome);
                    }
                }
                assert_eq!(outcomes, [RunOutcome::Cancelled]);
                assert_eq!(state.prompt_count.load(Ordering::SeqCst), 0);
            })
            .await
            .expect("startup cancellation must finish and close the event stream");
            gate.release.notify_one();
        }
    }

    #[tokio::test]
    async fn forks_the_session_the_connection_holds() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            fork_requires_open_session: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let handle = harness.open_session(dir.path(), "sess-1").await.unwrap();

        let thread_id = handle.fork().await.unwrap();

        assert_eq!(thread_id, "sess-forked");
        assert_eq!(
            state.forked_sessions.lock().unwrap().as_slice(),
            &["sess-1"]
        );
        // The fork is detached so the next connection can load it.
        assert_eq!(
            state.closed_sessions.lock().unwrap().as_slice(),
            &["sess-forked"]
        );
        drop(handle);
    }

    #[tokio::test]
    async fn rejects_fork_while_a_turn_runs() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            block_prompt_until_cancel: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Long task",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let error = handle.fork().await.unwrap_err();

        assert!(error.to_string().contains("run in progress"));
        assert!(state.forked_sessions.lock().unwrap().is_empty());
        handle.cancel_turn();
    }

    #[tokio::test]
    async fn reports_unsupported_fork_when_the_adapter_lacks_the_capability() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            supports_fork: false,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let handle = harness.open_session(dir.path(), "sess-1").await.unwrap();

        let error = handle.fork().await.unwrap_err();

        assert!(
            error
                .to_string()
                .contains("does not support forking sessions")
        );
        assert!(state.forked_sessions.lock().unwrap().is_empty());
        drop(handle);
    }

    #[tokio::test]
    async fn fails_queued_fork_with_initialize_error() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(StartupGate::default());
        let state = MockAgentState {
            initialize_gate: Some(Arc::clone(&gate)),
            fail_initialize: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let handle = harness.open_session(dir.path(), "sess-1").await.unwrap();

        timeout(std::time::Duration::from_secs(5), async {
            gate.started.notified().await;

            // Queue a fork while initialize is pending, then use a prompt ack as a
            // barrier to confirm wait_startup_abort moved the fork into StartupQueue.
            let mut fork = std::pin::pin!(handle.fork());
            tokio::select! {
                biased;
                result = &mut fork => {
                    panic!("fork resolved before initialize completed: {result:?}");
                }
                () = std::future::ready(()) => {}
            }
            handle
                .send_prompt(PromptInput {
                    prompt: "Queued behind fork".to_owned(),
                    images: Vec::new(),
                    model_settings: ModelSettings::default(),
                    permission_mode: PermissionMode::Auto,
                })
                .await
                .unwrap();

            gate.release.notify_one();

            let error = fork.await.unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("could not initialize MockACP ACP session")
                    && message.contains("initialize failed"),
                "expected initialize error, got: {message}"
            );
            assert!(
                !message.contains("the session has already ended"),
                "expected initialize error instead of closed-channel fallback, got: {message}"
            );
        })
        .await
        .expect("queued fork must resolve after initialize fails");
    }

    #[tokio::test]
    async fn opens_the_session_before_the_first_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState::full();
        let harness = state.harness();

        let handle = harness.open_session(dir.path(), "sess-1").await.unwrap();

        timeout(std::time::Duration::from_secs(5), async {
            while state.resumed_sessions.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session opens without a prompt");
        assert_eq!(
            state.resumed_sessions.lock().unwrap().as_slice(),
            &["sess-1"]
        );
        drop(handle);
    }

    #[tokio::test]
    async fn closes_session_during_initialization_and_session_resume() {
        for initializing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let gate = Arc::new(StartupGate::default());
            let state = MockAgentState {
                initialize_gate: initializing.then(|| Arc::clone(&gate)),
                resume_gate: (!initializing).then(|| Arc::clone(&gate)),
                ..MockAgentState::full()
            };
            let harness = state.harness();

            timeout(std::time::Duration::from_secs(5), async {
                let handle = open_and_send(
                    &harness,
                    dir.path(),
                    "sess-1",
                    "Close during startup",
                    Vec::new(),
                    ModelSettings::default(),
                )
                .await;
                gate.started.notified().await;
                timeout(std::time::Duration::from_secs(1), handle.close())
                    .await
                    .expect("startup close must acknowledge before the two-second fallback");
                assert_eq!(state.prompt_count.load(Ordering::SeqCst), 0);
            })
            .await
            .expect("startup close must finish");
            gate.release.notify_one();
        }
    }

    #[tokio::test]
    async fn ignores_replayed_history_when_starting_via_load_session() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            supports_resume: false,
            supports_load: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Continue",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut events = Vec::new();
        while let Some(event) = handle.next_event().await {
            let done = matches!(event, RunEvent::Finished(_));
            events.push(event);
            if done {
                break;
            }
        }

        assert!(!events.iter().any(|event| matches!(
            event,
            RunEvent::AssistantTextDelta { delta, .. } if delta.contains("Saved reply")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            RunEvent::AssistantTextDelta { delta, .. } if delta == "Working on it."
        )));
        assert!(matches!(
            events.last(),
            Some(RunEvent::Finished(RunOutcome::Succeeded))
        ));
    }

    #[tokio::test]
    async fn rejects_image_prompts_when_agent_does_not_advertise_image_support() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            supports_images: false,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Inspect",
            vec![t2code_harness::PromptImage {
                mime_type: "image/png".to_owned(),
                data: b"png".to_vec().into(),
            }],
            ModelSettings::default(),
        )
        .await;

        let mut finished = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::Finished(outcome) = event {
                finished = Some(outcome);
                break;
            }
        }

        assert!(matches!(
            finished,
            Some(RunOutcome::Failed(HarnessError::Other(message)))
                if message.contains("does not support image inputs")
        ));
        assert_eq!(state.prompt_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn falls_back_to_new_session_when_resume_returns_internal_no_rollout_error() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            resume_internal_no_rollout: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let created = harness
            .create_thread(dir.path(), &ModelSettings::default(), PermissionMode::Auto)
            .await
            .unwrap();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            &created.id,
            "Hello",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut finished = None;
        while let Some(event) = handle.next_event().await {
            if let RunEvent::Finished(outcome) = event {
                finished = Some(outcome);
                break;
            }
        }

        assert_eq!(finished, Some(RunOutcome::Succeeded));
        assert_eq!(state.prompt_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn applies_session_config_overrides_and_skips_unsupported_reasoning_effort() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState::full();
        let harness = state.harness().session_config("mode", "read-only");

        let thread = harness
            .create_thread(
                dir.path(),
                &ModelSettings {
                    model: Some("model-b".to_owned()),
                    reasoning_effort: Some("ultra-unsupported".to_owned()),
                },
                PermissionMode::Auto,
            )
            .await
            .unwrap();

        assert_eq!(thread.model.as_deref(), Some("Model B"));
        assert_eq!(thread.reasoning_effort.as_deref(), Some("low"));
        let calls = state.set_config_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                ("model".to_owned(), "model-b".to_owned()),
                ("mode".to_owned(), "read-only".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn maps_agent_cancelled_stop_reason_after_permission_deny_to_cancelled_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_permission: true,
            cancel_on_permission_deny: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Edit file",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut finished = None;
        while let Some(event) = handle.next_event().await {
            match event {
                RunEvent::ApprovalRequired(request) => {
                    handle
                        .respond(request.id, ApprovalDecision::Deny)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(outcome) => {
                    finished = Some(outcome);
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(finished, Some(RunOutcome::Cancelled));
    }

    #[tokio::test]
    async fn forwards_allow_for_session_when_acp_offers_allow_always() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            request_permission: true,
            allow_always_permission: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut handle = open_and_send(
            &harness,
            dir.path(),
            "sess-1",
            "Run tests",
            Vec::new(),
            ModelSettings::default(),
        )
        .await;

        let mut saw_approval = false;
        while let Some(event) = handle.next_event().await {
            match event {
                RunEvent::ApprovalRequired(request) => {
                    assert!(request.can_allow_for_session);
                    saw_approval = true;
                    handle
                        .respond(request.id, ApprovalDecision::AllowForSession)
                        .await
                        .unwrap();
                }
                RunEvent::Finished(_) => break,
                _ => {}
            }
        }

        assert!(saw_approval);
        assert_eq!(
            state.permission_outcomes.lock().unwrap().as_slice(),
            &[RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(PermissionOptionId::new("allow-always"))
            )]
        );
    }

    #[tokio::test]
    async fn consecutive_runs_without_message_ids_emit_distinct_assistant_item_ids() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            omit_message_ids: true,
            ..MockAgentState::full()
        };
        let harness = state.harness();

        let mut session = harness.open_session(dir.path(), "sess-1").await.unwrap();
        session
            .send_prompt(PromptInput {
                prompt: "First message".to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();
        let mut first_item_id = None;
        while let Some(event) = session.next_event().await {
            if let RunEvent::AssistantTextDelta { item_id, .. } = event {
                first_item_id = Some(item_id);
            } else if matches!(event, RunEvent::Finished(_)) {
                break;
            }
        }

        session
            .send_prompt(PromptInput {
                prompt: "Second message".to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();
        let mut second_item_id = None;
        while let Some(event) = session.next_event().await {
            if let RunEvent::AssistantTextDelta { item_id, .. } = event {
                second_item_id = Some(item_id);
            } else if matches!(event, RunEvent::Finished(_)) {
                break;
            }
        }

        assert!(first_item_id.is_some());
        assert!(second_item_id.is_some());
        assert_ne!(first_item_id, second_item_id);
    }

    #[tokio::test]
    async fn missing_executable_reports_not_installed_across_operations() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("definitely-not-installed-agent");
        let harness = AcpHarness::new(&missing).identity("missing", "Missing");

        assert!(!harness.is_installed());

        let list_err = harness.list_threads(dir.path()).await.unwrap_err();
        assert!(HarnessError::is_not_installed(&list_err));

        let models_err = harness.list_models(dir.path()).await.unwrap_err();
        assert!(HarnessError::is_not_installed(&models_err));

        let create_err = harness
            .create_thread(dir.path(), &ModelSettings::default(), PermissionMode::Auto)
            .await
            .unwrap_err();
        assert!(HarnessError::is_not_installed(&create_err));

        let archive_err = Harness::archive_thread(&harness, dir.path(), "sess-1")
            .await
            .unwrap_err();
        assert!(HarnessError::is_not_installed(&archive_err));

        let load_err = harness.load_thread(dir.path(), "sess-1").await.unwrap_err();
        assert!(HarnessError::is_not_installed(&load_err));

        let open_err = harness
            .open_session(dir.path(), "sess-1")
            .await
            .err()
            .expect("open_session should fail when binary is missing");
        assert!(HarnessError::is_not_installed(&open_err));
    }

    #[tokio::test]
    async fn cancels_background_activity_after_turn_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState {
            post_turn_update_trigger: Some(Arc::new(tokio::sync::Notify::new())),
            ..MockAgentState::full()
        };
        let harness = state.harness();
        let mut session = harness.open_session(dir.path(), "sess-1").await.unwrap();
        session
            .send_prompt(PromptInput {
                prompt: "Start background build".to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let RunEvent::Finished(outcome) = session.next_event().await.unwrap() {
                    assert_eq!(outcome, RunOutcome::Succeeded);
                    break;
                }
            }
            assert!(session.cancel_turn());
            assert!(matches!(
                session.next_event().await,
                Some(RunEvent::Activity { item_id, activity })
                    if item_id.as_str() == "tool-1"
                        && activity.status == Some(ActivityStatus::Failed)
            ));
        })
        .await
        .expect("timed out waiting for background cancellation");
        assert!(state.cancelled.load(Ordering::SeqCst));
        assert!(state.closed_sessions.lock().unwrap().is_empty());
        session.close().await;
    }

    #[tokio::test]
    async fn keeps_session_alive_across_turns_and_delivers_post_turn_background_updates() {
        let dir = tempfile::tempdir().unwrap();
        let trigger = Arc::new(tokio::sync::Notify::new());
        let state = MockAgentState {
            post_turn_update_trigger: Some(Arc::clone(&trigger)),
            ..MockAgentState::full()
        };
        let harness = state.harness();

        let mut session = harness.open_session(dir.path(), "sess-1").await.unwrap();
        session
            .send_prompt(PromptInput {
                prompt: "Start background build".to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();

        let mut first_finished = None;
        while let Some(event) = session.next_event().await {
            if let RunEvent::Finished(outcome) = event {
                first_finished = Some(outcome);
                break;
            }
        }
        assert_eq!(first_finished, Some(RunOutcome::Succeeded));
        assert!(state.closed_sessions.lock().unwrap().is_empty());
        assert_eq!(state.connection_count.load(Ordering::SeqCst), 1);

        trigger.notify_one();

        let first_bg = timeout(std::time::Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for background activity update")
            .expect("session channel closed early");
        assert!(matches!(
            first_bg,
            RunEvent::Activity {
                ref item_id,
                ref activity,
            } if item_id.as_str() == "tool-1"
                && activity.status == Some(ActivityStatus::Completed)
                && matches!(
                    &activity.kind,
                    AgentActivityKind::CommandExecution {
                        output: Some(output),
                        exit_code: Some(0),
                        ..
                    } if output == "bg done"
                )
        ));

        let second_bg = timeout(std::time::Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for background assistant message")
            .expect("session channel closed early");
        assert!(matches!(
            second_bg,
            RunEvent::AssistantTextDelta { ref item_id, ref delta }
                if item_id.as_str() == "bg-msg-1" && delta == "Background task finished."
        ));

        session
            .send_prompt(PromptInput {
                prompt: "Follow up".to_owned(),
                images: Vec::new(),
                model_settings: ModelSettings::default(),
                permission_mode: PermissionMode::Auto,
            })
            .await
            .unwrap();
        let mut second_finished = None;
        while let Some(event) = session.next_event().await {
            if let RunEvent::Finished(outcome) = event {
                second_finished = Some(outcome);
                break;
            }
        }
        assert_eq!(second_finished, Some(RunOutcome::Succeeded));
        assert_eq!(state.connection_count.load(Ordering::SeqCst), 1);
        assert_eq!(state.prompt_count.load(Ordering::SeqCst), 2);

        session.close().await;
        assert_eq!(
            state.closed_sessions.lock().unwrap().as_slice(),
            &["sess-1"]
        );
    }

    #[tokio::test]
    async fn permission_modes_apply_config_option_and_respect_session_overrides() {
        let mapping = PermissionModeConfig {
            config_id: "mode",
            read_only: Some("read-only"),
            auto: Some("agent"),
            full_access: Some("full-access"),
        };

        // 1. When permission_modes is Some(...), create_thread and send_prompt apply the mapped
        //    ACP SessionConfigOption for ReadOnly, Auto, and FullAccess.
        let dir = tempfile::tempdir().unwrap();
        let state = MockAgentState::full();
        let harness = state.harness().with_permission_modes(Some(mapping));

        harness
            .create_thread(
                dir.path(),
                &ModelSettings::default(),
                PermissionMode::ReadOnly,
            )
            .await
            .unwrap();
        assert_eq!(
            state.set_config_calls.lock().unwrap().as_slice(),
            &[("mode".to_owned(), "read-only".to_owned())]
        );
        state.set_config_calls.lock().unwrap().clear();

        let mut session = harness.open_session(dir.path(), "sess-1").await.unwrap();
        for (mode, expected) in [
            (PermissionMode::ReadOnly, Some("read-only")),
            (PermissionMode::Auto, Some("agent")),
            (PermissionMode::FullAccess, Some("full-access")),
        ] {
            state.set_config_calls.lock().unwrap().clear();
            session
                .send_prompt(PromptInput {
                    prompt: format!("Run with {mode:?}"),
                    images: Vec::new(),
                    model_settings: ModelSettings::default(),
                    permission_mode: mode,
                })
                .await
                .unwrap();
            while let Some(event) = session.next_event().await {
                if matches!(event, RunEvent::Finished(_)) {
                    break;
                }
            }
            let updates = state.set_config_calls.lock().unwrap().clone();
            if let Some(expected) = expected {
                assert_eq!(updates, vec![("mode".to_owned(), expected.to_owned())]);
            }
        }
        session.close().await;

        // 2. When permission_modes is None, no mode config option is set.
        let state_none = MockAgentState::full();
        let harness_none = state_none.harness().with_permission_modes(None);
        harness_none
            .create_thread(
                dir.path(),
                &ModelSettings::default(),
                PermissionMode::FullAccess,
            )
            .await
            .unwrap();
        assert!(state_none.set_config_calls.lock().unwrap().is_empty());

        // 3. Explicit .session_config(...) overrides still win over permission_modes.
        let state_override = MockAgentState::full();
        let harness_override = state_override
            .harness()
            .with_permission_modes(Some(mapping))
            .session_config("mode", "read-only");
        harness_override
            .create_thread(
                dir.path(),
                &ModelSettings::default(),
                PermissionMode::FullAccess,
            )
            .await
            .unwrap();
        assert_eq!(
            state_override.set_config_calls.lock().unwrap().as_slice(),
            &[
                ("mode".to_owned(), "full-access".to_owned()),
                ("mode".to_owned(), "read-only".to_owned()),
            ]
        );
    }
}
