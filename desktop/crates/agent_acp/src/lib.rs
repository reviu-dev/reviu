use agent_client_protocol::schema::{
  ProtocolVersion,
  v1::{
    AuthMethod, AvailableCommandsUpdate, CancelNotification, ClientCapabilities,
    ConfigOptionUpdate, ContentBlock, CurrentModeUpdate, FileSystemCapabilities, InitializeRequest,
    InitializeResponse, LoadSessionRequest, NewSessionRequest, PermissionOption, Plan,
    PromptRequest, ReadTextFileRequest, ReadTextFileResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionConfigSelectOption, SessionConfigSelectOptions,
    SessionConfigValueId, SessionId, SessionMode, SessionModeId, SessionUpdate as AcpSessionUpdate,
    SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, TextContent, ToolCall,
    ToolCallUpdate, UsageUpdate, WriteTextFileRequest, WriteTextFileResponse,
  },
};
use agent_client_protocol::{Agent, Client, ConnectionTo, Handled, UntypedMessage};
use anyhow::{Context, Result, anyhow};
use async_channel::{Receiver, Sender, unbounded};
use async_process::Command;

#[cfg(any(test, feature = "test-support"))]
pub mod stub;
mod terminal;
use futures::channel::oneshot;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
pub use terminal::{TerminalSnapshot, TerminalStore};

pub use agent_client_protocol::schema::v1::PermissionOptionKind;

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
  UserMessageChunk(agent_client_protocol::schema::v1::ContentChunk),
  AgentMessageChunk(agent_client_protocol::schema::v1::ContentChunk),
  AgentThoughtChunk(agent_client_protocol::schema::v1::ContentChunk),
  ToolCall(ToolCall),
  ToolCallUpdate(ToolCallUpdate),
  Plan(Plan),
  AvailableCommandsUpdate(AvailableCommandsUpdate),
  CurrentModeUpdate(CurrentModeUpdate),
  ConfigOptionUpdate(ConfigOptionUpdate),
  SessionInfoUpdate(agent_client_protocol::schema::v1::SessionInfoUpdate),
  UsageUpdate(UsageUpdate),
  CompactionUpdate(CompactionUpdate),
  CompactionSummaryChunk(CompactionSummaryChunk),
  Unknown,
}

impl From<AcpSessionUpdate> for AgentEvent {
  fn from(update: AcpSessionUpdate) -> Self {
    match update {
      AcpSessionUpdate::UserMessageChunk(update) => Self::UserMessageChunk(update),
      AcpSessionUpdate::AgentMessageChunk(update) => Self::AgentMessageChunk(update),
      AcpSessionUpdate::AgentThoughtChunk(update) => Self::AgentThoughtChunk(update),
      AcpSessionUpdate::ToolCall(update) => Self::ToolCall(update),
      AcpSessionUpdate::ToolCallUpdate(update) => Self::ToolCallUpdate(update),
      AcpSessionUpdate::Plan(update) => Self::Plan(update),
      AcpSessionUpdate::AvailableCommandsUpdate(update) => Self::AvailableCommandsUpdate(update),
      AcpSessionUpdate::CurrentModeUpdate(update) => Self::CurrentModeUpdate(update),
      AcpSessionUpdate::ConfigOptionUpdate(update) => Self::ConfigOptionUpdate(update),
      AcpSessionUpdate::SessionInfoUpdate(update) => Self::SessionInfoUpdate(update),
      AcpSessionUpdate::UsageUpdate(update) => Self::UsageUpdate(update),
      _ => Self::Unknown,
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionStatus {
  InProgress,
  Completed,
  Failed,
  Cancelled,
  Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum CompactionPatch<T> {
  Omitted,
  Clear,
  Value(T),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactionUpdate {
  pub compaction_id: String,
  pub status: CompactionStatus,
  pub summary: CompactionPatch<Vec<ContentBlock>>,
  pub error: CompactionPatch<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactionSummaryChunk {
  pub compaction_id: String,
  pub content: ContentBlock,
}
pub type ModelId = SessionConfigValueId;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
  pub model_id: ModelId,
  pub name: String,
  pub description: Option<String>,
}

impl ModelInfo {
  pub fn new(model_id: impl Into<ModelId>, name: impl Into<String>) -> Self {
    Self {
      model_id: model_id.into(),
      name: name.into(),
      description: None,
    }
  }

  pub fn description(mut self, description: impl Into<String>) -> Self {
    self.description = Some(description.into());
    self
  }
}

struct ModelConfigState {
  config_id: SessionConfigId,
  available_models: Vec<ModelInfo>,
  current_model_id: ModelId,
}

fn model_state_from_config_options(options: &[SessionConfigOption]) -> Option<ModelConfigState> {
  let option = options
    .iter()
    .find(|option| matches!(option.category, Some(SessionConfigOptionCategory::Model)))?;
  let SessionConfigKind::Select(selector) = &option.kind else {
    return None;
  };
  let mut available_models = Vec::new();
  let mut append_model = |model: &SessionConfigSelectOption| {
    available_models.push(ModelInfo {
      model_id: model.value.clone(),
      name: model.name.clone(),
      description: model.description.clone(),
    });
  };
  match &selector.options {
    SessionConfigSelectOptions::Ungrouped(models) => {
      for model in models {
        append_model(model);
      }
    }
    SessionConfigSelectOptions::Grouped(groups) => {
      for group in groups {
        for model in &group.options {
          append_model(model);
        }
      }
    }
    _ => return None,
  }
  Some(ModelConfigState {
    config_id: option.id.clone(),
    available_models,
    current_model_id: selector.current_value.clone(),
  })
}

pub use agent_client_protocol::schema::v1::{
  SessionConfigId as AcpSessionConfigId, SessionConfigKind as AcpSessionConfigKind,
  SessionConfigOption as AcpSessionConfigOption,
  SessionConfigOptionCategory as AcpSessionConfigOptionCategory,
  SessionConfigOptionValue as AcpSessionConfigOptionValue,
  SessionConfigSelect as AcpSessionConfigSelect,
  SessionConfigSelectGroup as AcpSessionConfigSelectGroup,
  SessionConfigSelectOption as AcpSessionConfigSelectOption,
  SessionConfigSelectOptions as AcpSessionConfigSelectOptions,
  SessionConfigValueId as AcpSessionConfigValueId, SessionMode as AcpSessionMode,
  SessionModeId as AcpSessionModeId,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PermissionPromptOption {
  pub option_id: String,
  pub label: String,
  pub kind: PermissionOptionKind,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PermissionPrompt {
  pub id: u64,
  pub tool_call_title: String,
  /// The full update from the request: kind, raw input, content and locations,
  /// so the card can show what is actually being approved.
  pub tool_call: agent_client_protocol::schema::v1::ToolCallUpdate,
  pub options: Vec<PermissionPromptOption>,
}

type PermissionReplyMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Option<String>>>>>;
type StderrBuffer = Arc<Mutex<VecDeque<String>>>;
type LastSessionUpdateState = Arc<Mutex<Option<LastSessionUpdate>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LastSessionUpdate {
  received_at: Instant,
  kind: &'static str,
}

#[derive(Clone, Debug)]
pub struct BackendConfig {
  pub label: String,
  pub command: String,
  pub args: Vec<String>,
  pub env: Vec<(String, String)>,
  /// Agent CLI the adapter shells out to. `None` when the adapter bundles its
  /// own agent, in which case `command` is the whole requirement.
  pub cli_executable: Option<String>,
  pub install_hint: String,
}

impl BackendConfig {
  pub fn new(label: impl Into<String>, command: impl Into<String>, args: Vec<String>) -> Self {
    Self {
      label: label.into(),
      command: command.into(),
      args,
      env: Vec::new(),
      cli_executable: None,
      install_hint: String::new(),
    }
  }

  pub fn env(mut self, env: Vec<(String, String)>) -> Self {
    self.env = env;
    self
  }

  pub fn cli_executable(mut self, cli: Option<impl Into<String>>) -> Self {
    self.cli_executable = cli.map(Into::into);
    self
  }

  pub fn install_hint(mut self, hint: impl Into<String>) -> Self {
    self.install_hint = hint.into();
    self
  }
}

#[derive(Debug, thiserror::Error)]
pub enum BackendAvailability {
  #[error("Available")]
  Ok,
  #[error("`{command}` not found on PATH. {install_hint}")]
  MissingBinary {
    command: String,
    install_hint: String,
  },
}

impl BackendConfig {
  /// Swaps the spawned program (tests and the driver); the packaged args and
  /// the agent CLI belong to the default command, so they are dropped.
  pub fn with_command(mut self, command: impl Into<String>) -> Self {
    self.command = command.into();
    self.args = Vec::new();
    self.cli_executable = None;
    self
  }

  /// Check that the adapter command and the agent CLI it drives are on PATH.
  pub fn check_availability(&self) -> BackendAvailability {
    let missing = [Some(self.command.as_str()), self.cli_executable.as_deref()]
      .into_iter()
      .flatten()
      .find(|binary| which::which(binary).is_err());

    match missing {
      None => BackendAvailability::Ok,
      Some(command) => BackendAvailability::MissingBinary {
        command: command.to_string(),
        install_hint: self.install_hint.clone(),
      },
    }
  }
}

pub fn parse_command_string(s: &str) -> Result<(PathBuf, Vec<String>)> {
  let parts = shell_words::split(s).context("invalid command string")?;
  let first = parts.first().ok_or_else(|| anyhow!("empty command"))?;
  Ok((PathBuf::from(first), parts[1..].to_vec()))
}

/// What the agent did with a steering request (`_session/steering`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerOutcome {
  /// Delivered into the running turn; that turn's prompt still owns the end.
  Injected,
  /// No turn was running and the agent started a detached one by itself.
  StartedNewTurn,
  /// No turn was running; the client should send a normal prompt instead.
  PromptRequired,
}

/// Extension method claude-agent-acp exposes to steer the running turn. A
/// plain second `session/prompt` would queue behind it as a fresh turn.
const STEER_METHOD: &str = "_session/steering";

/// Agents advertise the steering extension under `_meta.steering.supported`.
fn parse_steering_support(meta: Option<&agent_client_protocol::schema::v1::Meta>) -> bool {
  meta
    .and_then(|meta| meta.get("steering"))
    .and_then(|steering| steering.get("supported"))
    .and_then(serde_json::Value::as_bool)
    .unwrap_or(false)
}

fn parse_steer_outcome(value: &serde_json::Value) -> SteerOutcome {
  match value.get("outcome").and_then(|v| v.as_str()) {
    Some("startedNewTurn") => SteerOutcome::StartedNewTurn,
    Some("promptRequired") => SteerOutcome::PromptRequired,
    _ => SteerOutcome::Injected,
  }
}

enum DriverCmd {
  Prompt {
    blocks: Vec<ContentBlock>,
    reply: oneshot::Sender<Result<StopReason>>,
  },
  Steer {
    blocks: Vec<ContentBlock>,
    reply: oneshot::Sender<Result<SteerOutcome>>,
  },
  Cancel,
  Stop,
  SetMode {
    mode_id: SessionModeId,
    reply: oneshot::Sender<Result<()>>,
  },
  SetModel {
    model_id: ModelId,
    reply: oneshot::Sender<Result<()>>,
  },
  SetConfigOption {
    config_id: SessionConfigId,
    value: SessionConfigOptionValue,
    reply: oneshot::Sender<Result<()>>,
  },
}

/// Spawns a detached `Future<Output = ()>` on the caller's executor.
pub trait DriverSpawner: Send + Sync + 'static {
  fn spawn(&self, future: futures::future::BoxFuture<'static, ()>);
}

impl<F> DriverSpawner for F
where
  F: Fn(futures::future::BoxFuture<'static, ()>) + Send + Sync + 'static,
{
  fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
    self(future);
  }
}

/// Snapshot of metadata returned by the agent during `initialize`.
#[derive(Clone, Debug, Default)]
pub struct AgentInitInfo {
  pub name: Option<String>,
  pub version: Option<String>,
  pub auth_methods: Vec<AuthMethodInfo>,
  pub supports_load_session: bool,
  /// Whether the agent accepts `ContentBlock::Image` in prompts.
  pub supports_images: bool,
  /// Whether the agent answers `_session/steering`; agents without it can only
  /// take a message at the next turn boundary.
  pub supports_steering: bool,
  pub session_id: Option<String>,
  pub available_modes: Vec<SessionMode>,
  pub current_mode_id: Option<SessionModeId>,
  pub available_models: Vec<ModelInfo>,
  pub current_model_id: Option<ModelId>,
  pub config_options: Vec<SessionConfigOption>,
}

#[derive(Clone, Debug)]
pub struct AuthMethodInfo {
  pub id: String,
  pub name: String,
  pub description: Option<String>,
  /// If the agent advertises a terminal-based login, the command line to run.
  pub terminal_command: Option<TerminalAuthCommand>,
}

#[derive(Clone, Debug)]
pub struct TerminalAuthCommand {
  command: Option<String>,
  pub args: Vec<String>,
  pub env: Vec<(String, String)>,
}

impl TerminalAuthCommand {
  /// Render as a single shell-safe command string. `base_args` are the
  /// backend's own args, without which first-class terminal auth would resolve
  /// to the wrong program (`npx` alone rather than the packaged adapter).
  pub fn to_shell_string(&self, executable: &str, base_args: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in &self.env {
      parts.push(format!("{}={}", k, shell_words::quote(v)));
    }
    // Installed agents live under `Application Support`: the space must survive.
    parts.push(shell_words::quote(self.command.as_deref().unwrap_or(executable)).to_string());
    if self.command.is_none() {
      for arg in base_args {
        parts.push(shell_words::quote(arg).to_string());
      }
    }
    for arg in &self.args {
      parts.push(shell_words::quote(arg).to_string());
    }
    parts.join(" ")
  }

  /// Try launching the command in the user's native terminal; false on failure.
  pub fn try_launch_terminal(&self, executable: &str, base_args: &[String]) -> bool {
    let shell_cmd = self.to_shell_string(executable, base_args);
    #[cfg(target_os = "macos")]
    {
      let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
      let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
      return std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .spawn()
        .is_ok();
    }
    #[cfg(target_os = "linux")]
    {
      let bash_cmd = format!("{shell_cmd}; echo; echo 'Press Enter to close'; read _",);
      for term in ["x-terminal-emulator", "gnome-terminal", "konsole", "xterm"] {
        if std::process::Command::new(term)
          .arg("-e")
          .arg("bash")
          .arg("-c")
          .arg(&bash_cmd)
          .spawn()
          .is_ok()
        {
          return true;
        }
      }
      return false;
    }
    #[cfg(target_os = "windows")]
    {
      let full = format!("start \"\" cmd /k {shell_cmd}");
      return gpui_util::new_std_command("cmd")
        .arg("/c")
        .arg(full)
        .spawn()
        .is_ok();
    }
    #[allow(unreachable_code)]
    {
      let _ = shell_cmd;
      false
    }
  }
}

/// Multi-turn session against a running ACP agent. Drop kills the child.
pub struct AgentSession {
  cmd_tx: Sender<DriverCmd>,
  event_rx: Option<Receiver<AgentEvent>>,
  permission_rx: Option<Receiver<PermissionPrompt>>,
  permission_replies: PermissionReplyMap,
  init_info: AgentInitInfo,
  terminal_store: Arc<TerminalStore>,
  terminal_updates_rx: Option<Receiver<String>>,
}

impl AgentSession {
  /// Spawn the agent backend and create a new session in `cwd`.
  pub async fn spawn(
    backend: BackendConfig,
    cwd: PathBuf,
    spawner: impl DriverSpawner,
  ) -> Result<Self> {
    Self::spawn_inner(backend, cwd, None, spawner).await
  }

  pub async fn spawn_with_load(
    backend: BackendConfig,
    cwd: PathBuf,
    load_session_id: String,
    spawner: impl DriverSpawner,
  ) -> Result<Self> {
    Self::spawn_inner(backend, cwd, Some(load_session_id), spawner).await
  }

  async fn spawn_inner(
    backend: BackendConfig,
    cwd: PathBuf,
    load_session: Option<String>,
    spawner: impl DriverSpawner,
  ) -> Result<Self> {
    let mut cmd = Command::from(gpui_util::new_std_command(&backend.command));
    cmd.args(&backend.args);
    terminal::apply_color_env(&mut cmd);
    for (key, value) in &backend.env {
      cmd.env(key, value);
    }
    cmd.current_dir(&cwd);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
      .spawn()
      .with_context(|| format!("spawn {} {:?}", backend.command, backend.args))?;
    let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    let stderr = child.stderr.take();
    let transport = agent_client_protocol::ByteStreams::new(stdin, stdout);

    let (cmd_tx, cmd_rx) = unbounded::<DriverCmd>();
    let (event_tx, event_rx) = unbounded::<AgentEvent>();
    let (permission_tx, permission_rx) = unbounded::<PermissionPrompt>();
    let permission_replies: PermissionReplyMap = Arc::new(Mutex::new(HashMap::new()));
    let (terminal_updates_tx, terminal_updates_rx) = unbounded::<String>();
    let terminal_store = TerminalStore::new(terminal_updates_tx);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<AgentInitInfo>>();

    let stderr_buffer = Arc::new(Mutex::new(VecDeque::new()));
    if let Some(stderr) = stderr {
      let stderr_future: futures::future::BoxFuture<'static, ()> =
        Box::pin(forward_stderr(stderr, stderr_buffer.clone()));
      spawner.spawn(stderr_future);
    }

    let driver_future = Box::pin(run_driver(
      transport,
      cwd,
      load_session,
      cmd_rx,
      event_tx,
      permission_tx,
      permission_replies.clone(),
      terminal_store.clone(),
      ready_tx,
      child,
    ));
    spawner.spawn(driver_future);

    use futures::FutureExt;
    let init_info = futures::select_biased! {
      result = ready_rx.fuse() => match result {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => return Err(with_launch_stderr(e, &stderr_buffer)),
        Err(_) => return Err(with_launch_stderr(
          anyhow!("Agent process exited before it became ready."),
          &stderr_buffer,
        )),
      },
      _ = smol::Timer::after(Duration::from_secs(60)).fuse() => {
        return Err(anyhow!("Agent did not respond within 60s. Check Node.js installation and network."));
      }
    };

    Ok(Self {
      cmd_tx,
      event_rx: Some(event_rx),
      permission_rx: Some(permission_rx),
      permission_replies,
      init_info,
      terminal_store,
      terminal_updates_rx: Some(terminal_updates_rx),
    })
  }

  /// Live terminals the agent runs through this session.
  pub fn terminal_store(&self) -> Arc<TerminalStore> {
    self.terminal_store.clone()
  }

  /// Channel carrying the id of every terminal whose state changed.
  pub fn take_terminal_updates(&mut self) -> Option<Receiver<String>> {
    self.terminal_updates_rx.take()
  }

  pub fn init_info(&self) -> &AgentInitInfo {
    &self.init_info
  }

  /// Take ownership of the permission prompt stream. Returns `None` if already taken.
  pub fn take_permission_prompts(&mut self) -> Option<Receiver<PermissionPrompt>> {
    self.permission_rx.take()
  }

  /// Answer a pending permission prompt. `option_id = None` cancels.
  pub fn answer_permission(&self, prompt_id: u64, option_id: Option<String>) {
    let sender = self
      .permission_replies
      .lock()
      .ok()
      .and_then(|mut map| map.remove(&prompt_id));
    if let Some(tx) = sender {
      let _ = tx.send(option_id);
    }
  }

  /// Take ownership of the event stream. Returns `None` if already taken.
  pub fn take_events(&mut self) -> Option<Receiver<AgentEvent>> {
    self.event_rx.take()
  }

  /// Cancel the in-flight prompt (best effort).
  pub fn cancel(&self) {
    let _ = self.cmd_tx.try_send(DriverCmd::Cancel);
  }

  /// Stop the driver and kill the agent process (best effort).
  pub fn stop(&self) {
    let _ = self.cmd_tx.try_send(DriverCmd::Stop);
  }

  /// Set the active session mode (e.g. Plan/Build for Claude, reasoning effort for Codex).
  pub async fn set_mode(&self, mode_id: SessionModeId) -> Result<()> {
    let (tx, rx) = oneshot::channel();
    self
      .cmd_tx
      .send(DriverCmd::SetMode { mode_id, reply: tx })
      .await
      .map_err(|_| anyhow!("agent driver closed"))?;
    rx.await
      .map_err(|_| anyhow!("agent driver dropped reply"))?
  }

  /// Set the active model for the session.
  pub async fn set_model(&self, model_id: ModelId) -> Result<()> {
    let (tx, rx) = oneshot::channel();
    self
      .cmd_tx
      .send(DriverCmd::SetModel {
        model_id,
        reply: tx,
      })
      .await
      .map_err(|_| anyhow!("agent driver closed"))?;
    rx.await
      .map_err(|_| anyhow!("agent driver dropped reply"))?
  }

  /// Set a value on an arbitrary session config option (thinking budget, verbosity, etc).
  pub async fn set_config_option(
    &self,
    config_id: SessionConfigId,
    value: SessionConfigOptionValue,
  ) -> Result<()> {
    let (tx, rx) = oneshot::channel();
    self
      .cmd_tx
      .send(DriverCmd::SetConfigOption {
        config_id,
        value,
        reply: tx,
      })
      .await
      .map_err(|_| anyhow!("agent driver closed"))?;
    rx.await
      .map_err(|_| anyhow!("agent driver dropped reply"))?
  }

  /// Send a plain-text prompt and wait for the agent's `stop_reason`.
  pub async fn send_prompt(&self, text: impl Into<String>) -> Result<StopReason> {
    self
      .send_prompt_blocks(vec![ContentBlock::Text(TextContent::new(text.into()))])
      .await
  }

  /// Send a prompt made of arbitrary content blocks (text, resource links, embedded resources).
  pub async fn send_prompt_blocks(&self, blocks: Vec<ContentBlock>) -> Result<StopReason> {
    let (tx, rx) = oneshot::channel();
    self
      .cmd_tx
      .send(DriverCmd::Prompt { blocks, reply: tx })
      .await
      .map_err(|_| anyhow!("agent driver closed"))?;
    rx.await
      .map_err(|_| anyhow!("agent driver dropped reply"))?
  }

  /// Inject a prompt into the running turn via the steering extension.
  pub async fn steer_prompt_blocks(&self, blocks: Vec<ContentBlock>) -> Result<SteerOutcome> {
    let (tx, rx) = oneshot::channel();
    self
      .cmd_tx
      .send(DriverCmd::Steer { blocks, reply: tx })
      .await
      .map_err(|_| anyhow!("agent driver closed"))?;
    rx.await
      .map_err(|_| anyhow!("agent driver dropped reply"))?
  }
}

impl Drop for AgentSession {
  fn drop(&mut self) {
    let _ = self.cmd_tx.try_send(DriverCmd::Stop);
    self.cmd_tx.close();
  }
}

fn auth_method_id(method: &AuthMethod) -> &str {
  method.id().0.as_ref()
}

fn auth_method_name(method: &AuthMethod) -> &str {
  method.name()
}

fn auth_method_description(method: &AuthMethod) -> Option<&str> {
  method.description()
}

fn auth_method_terminal_command(m: &AuthMethod) -> Option<TerminalAuthCommand> {
  match m {
    AuthMethod::Terminal(x) => Some(TerminalAuthCommand {
      command: None,
      args: x.args.clone(),
      env: x.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    }),
    _ => auth_method_meta_terminal_command(m),
  }
}

fn auth_method_meta_terminal_command(m: &AuthMethod) -> Option<TerminalAuthCommand> {
  #[derive(serde::Deserialize)]
  struct MetaTerminalAuth {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
  }

  let auth =
    serde_json::from_value::<MetaTerminalAuth>(m.meta()?.get("terminal-auth")?.clone()).ok()?;
  Some(TerminalAuthCommand {
    command: Some(auth.command),
    args: auth.args,
    env: auth.env.into_iter().collect(),
  })
}

// Prefer AllowOnce over AllowAlways; return None for reject-only sets so
// destructive defaults never auto-apply.
fn parse_compaction_status(value: &serde_json::Value) -> Option<CompactionStatus> {
  let raw = value.as_str()?;
  Some(match raw {
    "in_progress" => CompactionStatus::InProgress,
    "completed" => CompactionStatus::Completed,
    "failed" => CompactionStatus::Failed,
    "cancelled" | "canceled" => CompactionStatus::Cancelled,
    other => CompactionStatus::Other(other.to_string()),
  })
}

fn parse_content_patch(value: Option<&serde_json::Value>) -> CompactionPatch<Vec<ContentBlock>> {
  match value {
    None => CompactionPatch::Omitted,
    Some(value) if value.is_null() => CompactionPatch::Clear,
    Some(value) => serde_json::from_value::<Vec<ContentBlock>>(value.clone())
      .map(CompactionPatch::Value)
      .unwrap_or(CompactionPatch::Omitted),
  }
}

fn parse_string_patch(value: Option<&serde_json::Value>) -> CompactionPatch<String> {
  match value {
    None => CompactionPatch::Omitted,
    Some(value) if value.is_null() => CompactionPatch::Clear,
    Some(value) => value
      .as_str()
      .map(|value| CompactionPatch::Value(value.to_string()))
      .unwrap_or(CompactionPatch::Omitted),
  }
}

fn agent_event_from_session_update_value(update: &serde_json::Value) -> Option<AgentEvent> {
  let kind = update
    .get("sessionUpdate")
    .and_then(serde_json::Value::as_str)?;
  match kind {
    "compaction_update" => Some(AgentEvent::CompactionUpdate(CompactionUpdate {
      compaction_id: update.get("compactionId")?.as_str()?.to_string(),
      status: parse_compaction_status(update.get("status")?)?,
      summary: parse_content_patch(update.get("summary")),
      error: parse_string_patch(update.get("error")),
    })),
    "compaction_summary_chunk" => {
      Some(AgentEvent::CompactionSummaryChunk(CompactionSummaryChunk {
        compaction_id: update.get("compactionId")?.as_str()?.to_string(),
        content: serde_json::from_value(update.get("content")?.clone()).ok()?,
      }))
    }
    _ => serde_json::from_value::<AcpSessionUpdate>(update.clone())
      .ok()
      .map(AgentEvent::from),
  }
}

/// Updates that mirror transcript content during a `session/load` replay.
/// Config, mode, model and command updates stay useful and pass through.
fn is_replayable_content(update: &AgentEvent) -> bool {
  matches!(
    update,
    AgentEvent::UserMessageChunk(_)
      | AgentEvent::AgentMessageChunk(_)
      | AgentEvent::AgentThoughtChunk(_)
      | AgentEvent::ToolCall(_)
      | AgentEvent::ToolCallUpdate(_)
      | AgentEvent::Plan(_)
      | AgentEvent::CompactionUpdate(_)
      | AgentEvent::CompactionSummaryChunk(_)
  )
}

fn session_update_kind(update: &AgentEvent) -> &'static str {
  match update {
    AgentEvent::UserMessageChunk(_) => "user_message_chunk",
    AgentEvent::AgentMessageChunk(_) => "agent_message_chunk",
    AgentEvent::AgentThoughtChunk(_) => "agent_thought_chunk",
    AgentEvent::ToolCall(_) => "tool_call",
    AgentEvent::ToolCallUpdate(_) => "tool_call_update",
    AgentEvent::Plan(_) => "plan",
    AgentEvent::AvailableCommandsUpdate(_) => "available_commands_update",
    AgentEvent::CurrentModeUpdate(_) => "current_mode_update",
    AgentEvent::ConfigOptionUpdate(_) => "config_option_update",
    AgentEvent::SessionInfoUpdate(_) => "session_info_update",
    AgentEvent::UsageUpdate(_) => "usage_update",
    AgentEvent::CompactionUpdate(_) => "compaction_update",
    AgentEvent::CompactionSummaryChunk(_) => "compaction_summary_chunk",
    AgentEvent::Unknown => "unknown",
  }
}

fn prompt_response_log_label(
  response: &std::result::Result<
    agent_client_protocol::schema::v1::PromptResponse,
    agent_client_protocol::Error,
  >,
) -> String {
  match response {
    Ok(response) => format!("stop_reason={:?}", response.stop_reason),
    Err(error) => format!("error_code={:?}", error.code),
  }
}

fn trace_last_session_update(trace: &LastSessionUpdateState) -> Option<LastSessionUpdate> {
  trace.lock().ok().and_then(|trace| *trace)
}

fn pick_default_permission_option(
  options: &[PermissionOption],
) -> Option<agent_client_protocol::schema::v1::PermissionOptionId> {
  let by_kind = |kind: &PermissionOptionKind| {
    options
      .iter()
      .find(|o| &o.kind == kind)
      .map(|o| o.option_id.clone())
  };
  by_kind(&PermissionOptionKind::AllowOnce).or_else(|| by_kind(&PermissionOptionKind::AllowAlways))
}

// Resolve `path` against `root`; reject anything that escapes `root` via
// `..` or symlinks. Handles non-existent targets by canonicalizing the
// nearest existing ancestor first.
fn validate_path_in_root(path: &std::path::Path, root: &std::path::Path) -> Result<PathBuf> {
  let root = root
    .canonicalize()
    .with_context(|| format!("canonicalize root {root:?}"))?;
  let mut anchor = path.to_path_buf();
  let mut tail: Vec<std::ffi::OsString> = Vec::new();
  loop {
    if anchor.exists() {
      break;
    }
    match (anchor.parent(), anchor.file_name()) {
      (Some(parent), Some(name)) => {
        tail.push(name.to_os_string());
        anchor = parent.to_path_buf();
      }
      _ => return Err(anyhow!("path has no existing ancestor: {path:?}")),
    }
  }
  let mut resolved = anchor
    .canonicalize()
    .with_context(|| format!("canonicalize {anchor:?}"))?;
  for name in tail.into_iter().rev() {
    resolved.push(name);
  }
  if !resolved.starts_with(&root) {
    return Err(anyhow!(
      "path {resolved:?} is outside the workspace root {root:?}"
    ));
  }
  Ok(resolved)
}

/// Adapters occasionally dump huge payloads on stderr (model instruction templates,
/// full API bodies); cap each line so real errors above stay visible.
const STDERR_LINE_MAX_CHARS: usize = 2000;
const STDERR_BACKLOG_LINES: usize = 40;

fn truncate_stderr_line(line: &str) -> std::borrow::Cow<'_, str> {
  if line.chars().count() <= STDERR_LINE_MAX_CHARS {
    return std::borrow::Cow::Borrowed(line);
  }
  let head: String = line.chars().take(STDERR_LINE_MAX_CHARS).collect();
  let dropped = line.chars().count() - STDERR_LINE_MAX_CHARS;
  std::borrow::Cow::Owned(format!("{head} [... {dropped} chars truncated]"))
}

fn push_stderr_line(buffer: &StderrBuffer, line: String) {
  let Ok(mut buffer) = buffer.lock() else {
    return;
  };
  if buffer.len() == STDERR_BACKLOG_LINES {
    buffer.pop_front();
  }
  buffer.push_back(line);
}

fn stderr_backlog(buffer: &StderrBuffer) -> Option<String> {
  let buffer = buffer.lock().ok()?;
  (!buffer.is_empty()).then(|| buffer.iter().cloned().collect::<Vec<_>>().join("\n"))
}

fn with_launch_stderr(error: anyhow::Error, buffer: &StderrBuffer) -> anyhow::Error {
  let mut message = error.to_string();
  if let Some(stderr) = stderr_backlog(buffer) {
    message.push_str("\n\nLast stderr:\n");
    message.push_str(&stderr);
  }
  anyhow!(message)
}

async fn forward_stderr(stderr: async_process::ChildStderr, buffer: StderrBuffer) {
  use futures::io::{AsyncBufReadExt, BufReader};
  let reader = BufReader::new(stderr);
  let mut lines = reader.lines();
  while let Some(Ok(line)) = futures::stream::StreamExt::next(&mut lines).await {
    let stripped = ansi_text::strip_ansi_escapes(&line);
    let line = truncate_stderr_line(&stripped).to_string();
    push_stderr_line(&buffer, line.clone());
    log::info!("[acp-server] {line}");
  }
}

/// A task spawned on the connection shuts the whole connection down when it
/// returns an error, so a failed reply is only logged: it means the agent is gone.
fn respond_from_task<T: agent_client_protocol::JsonRpcResponse>(
  responder: agent_client_protocol::Responder<T>,
  result: agent_client_protocol::Result<T>,
) {
  if let Err(error) = responder.respond_with_result(result) {
    log::warn!("[acp] could not answer the agent: {error}");
  }
}

async fn run_driver(
  transport: agent_client_protocol::ByteStreams<
    async_process::ChildStdin,
    async_process::ChildStdout,
  >,
  cwd: PathBuf,
  load_session: Option<String>,
  cmd_rx: Receiver<DriverCmd>,
  event_tx: Sender<AgentEvent>,
  permission_tx: Sender<PermissionPrompt>,
  permission_replies: PermissionReplyMap,
  terminal_store: Arc<TerminalStore>,
  ready_tx: oneshot::Sender<Result<AgentInitInfo>>,
  mut child: async_process::Child,
) {
  let event_tx_inner = event_tx.clone();
  let fs_root_read = cwd.clone();
  let fs_root_write = cwd.clone();
  let terminal_cwd = cwd.clone();
  let terminal_counter = Arc::new(AtomicU64::new(1));
  let term_create = terminal_store.clone();
  let term_output = terminal_store.clone();
  let term_wait = terminal_store.clone();
  let term_kill = terminal_store.clone();
  let term_release = terminal_store.clone();
  let permission_counter = Arc::new(AtomicU64::new(1));
  // `session/load` replays the whole session history as ordinary updates; the
  // host already holds the transcript, so replayed content must not reach it.
  let replaying = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let replaying_gate = replaying.clone();
  let last_session_update: LastSessionUpdateState = Arc::new(Mutex::new(None));
  let last_session_update_for_notifications = last_session_update.clone();
  let term_meta = terminal_store.clone();
  let result = Client
    .builder()
    .on_receive_notification(
      async move |notification: UntypedMessage, _connection: ConnectionTo<Agent>| {
        if notification.method() != "session/update" {
          return Ok(Handled::No {
            message: (notification, _connection),
            retry: false,
          });
        }
        let Some(update_value) = notification.params().get("update") else {
          return Ok(Handled::Yes);
        };
        // Codex-style agents run commands themselves and stream the output
        // through tool-call metadata; feed it into the terminal store even
        // during a replay, so reloaded conversations keep their output.
        if let Ok(update) = serde_json::from_value::<AcpSessionUpdate>(update_value.clone()) {
          crate::terminal::inspect_session_update(&term_meta, &update);
        }
        let Some(event) = agent_event_from_session_update_value(update_value) else {
          log::debug!("[acp] session/update kind=unknown");
          return Ok(Handled::Yes);
        };
        let kind = session_update_kind(&event);
        if let Ok(mut last) = last_session_update_for_notifications.lock() {
          *last = Some(LastSessionUpdate {
            received_at: Instant::now(),
            kind,
          });
        }
        log::debug!("[acp] session/update kind={kind}");
        if replaying_gate.load(Ordering::Relaxed) && is_replayable_content(&event) {
          return Ok(Handled::Yes);
        }
        let _ = event_tx_inner.send(event).await;
        Ok(Handled::Yes)
      },
      agent_client_protocol::on_receive_notification!(),
    )
    .on_receive_request(
      {
        let permission_tx = permission_tx.clone();
        let permission_replies = permission_replies.clone();
        let permission_counter = permission_counter.clone();
        async move |request: RequestPermissionRequest, responder, connection: ConnectionTo<Agent>| {
          use futures::FutureExt;
          let id = permission_counter.fetch_add(1, Ordering::Relaxed);
          let title = request
            .tool_call
            .fields
            .title
            .clone()
            .unwrap_or_else(|| "Permission required".to_string());
          let prompt = PermissionPrompt {
            id,
            tool_call_title: title,
            tool_call: request.tool_call.clone(),
            options: request
              .options
              .iter()
              .map(|o| PermissionPromptOption {
                option_id: o.option_id.0.to_string(),
                label: o.name.clone(),
                kind: o.kind,
              })
              .collect(),
          };
          let (reply_tx, reply_rx) = oneshot::channel::<Option<String>>();
          if let Ok(mut map) = permission_replies.lock() {
            map.insert(id, reply_tx);
          }
          if permission_tx.send(prompt).await.is_err() {
            // No listener: fall back to safe default.
            permission_replies.lock().ok().map(|mut m| m.remove(&id));
            let outcome = match pick_default_permission_option(&request.options) {
              Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
              None => RequestPermissionOutcome::Cancelled,
            };
            return responder.respond(RequestPermissionResponse::new(outcome));
          }

          // Handlers run on the connection's only dispatch loop: waiting for
          // the user here would stall every other message from the agent.
          let permission_replies = permission_replies.clone();
          connection.spawn(async move {
            let timeout = smol::Timer::after(Duration::from_secs(300)).fuse();
            futures::pin_mut!(timeout);
            let outcome = futures::select_biased! {
              answer = reply_rx.fuse() => {
                match answer.ok().flatten() {
                  Some(option_id) => RequestPermissionOutcome::Selected(
                    SelectedPermissionOutcome::new(option_id),
                  ),
                  None => RequestPermissionOutcome::Cancelled,
                }
              }
              _ = timeout => {
                permission_replies.lock().ok().map(|mut m| m.remove(&id));
                RequestPermissionOutcome::Cancelled
              }
            };
            respond_from_task(responder, Ok(RequestPermissionResponse::new(outcome)));
            Ok(())
          })
        }
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: ReadTextFileRequest, responder, _connection| {
        let root = fs_root_read.clone();
        let content = smol::unblock(move || -> Result<String> {
          let resolved = validate_path_in_root(&request.path, &root)?;
          let mut text =
            std::fs::read_to_string(&resolved).with_context(|| format!("read {resolved:?}"))?;
          if let Some(line) = request.line {
            let start = line.saturating_sub(1) as usize;
            let mut lines: Vec<&str> = text.lines().collect();
            if start >= lines.len() {
              text = String::new();
            } else {
              let end = match request.limit {
                Some(limit) => (start + limit as usize).min(lines.len()),
                None => lines.len(),
              };
              lines = lines[start..end].to_vec();
              text = lines.join("\n");
            }
          }
          Ok(text)
        })
        .await;
        match content {
          Ok(text) => responder.respond(ReadTextFileResponse::new(text)),
          Err(e) => Err(
            agent_client_protocol::Error::internal_error()
              .data(serde_json::Value::String(e.to_string())),
          ),
        }
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: WriteTextFileRequest, responder, _connection| {
        let root = fs_root_write.clone();
        let result = smol::unblock(move || -> Result<()> {
          let resolved = validate_path_in_root(&request.path, &root)?;
          if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
              .with_context(|| format!("create_dir_all {parent:?}"))?;
          }
          std::fs::write(&resolved, request.content)
            .with_context(|| format!("write {resolved:?}"))?;
          Ok(())
        })
        .await;
        match result {
          Ok(()) => responder.respond(WriteTextFileResponse::new()),
          Err(e) => Err(
            agent_client_protocol::Error::internal_error()
              .data(serde_json::Value::String(e.to_string())),
          ),
        }
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: agent_client_protocol::schema::v1::CreateTerminalRequest,
                  responder,
                  _connection| {
        let id = format!("term-{}", terminal_counter.fetch_add(1, Ordering::Relaxed));
        let env = request.env.into_iter().map(|v| (v.name, v.value)).collect();
        let cwd = request.cwd.unwrap_or_else(|| terminal_cwd.clone());
        match crate::terminal::spawn_terminal(
          &term_create,
          id.clone(),
          request.command,
          request.args,
          env,
          cwd,
          request.output_byte_limit,
        ) {
          Ok(()) => responder.respond(agent_client_protocol::schema::v1::CreateTerminalResponse::new(
            agent_client_protocol::schema::v1::TerminalId::new(std::sync::Arc::<str>::from(
              id.as_str(),
            )),
          )),
          Err(e) => Err(
            agent_client_protocol::Error::internal_error()
              .data(serde_json::Value::String(e.to_string())),
          ),
        }
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: agent_client_protocol::schema::v1::TerminalOutputRequest,
                  responder,
                  _connection| {
        let id = request.terminal_id.0.as_ref();
        match term_output.snapshot(id).zip(term_output.agent_output(id)) {
          Some((snap, (output, truncated))) => {
            let mut response =
              agent_client_protocol::schema::v1::TerminalOutputResponse::new(output, truncated);
            if snap.finished {
              response = response.exit_status(
                agent_client_protocol::schema::v1::TerminalExitStatus::new()
                  .exit_code(snap.exit_code)
                  .signal(snap.signal),
              );
            }
            responder.respond(response)
          }
          None => Err(agent_client_protocol::Error::invalid_params()),
        }
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: agent_client_protocol::schema::v1::WaitForTerminalExitRequest,
                  responder,
                  connection: ConnectionTo<Agent>| {
        let id = request.terminal_id.0.to_string();
        let store = term_wait.clone();
        // A command can outlive the turn (a dev server): waiting for it on the
        // dispatch loop would block the agent's other terminals and updates.
        connection.spawn(async move {
          let result = loop {
            match store.snapshot(&id) {
              Some(snap) if snap.finished => {
                break Ok(
                  agent_client_protocol::schema::v1::WaitForTerminalExitResponse::new(
                    agent_client_protocol::schema::v1::TerminalExitStatus::new()
                      .exit_code(snap.exit_code)
                      .signal(snap.signal),
                  ),
                );
              }
              Some(_) => smol::Timer::after(Duration::from_millis(30)).await,
              None => break Err(agent_client_protocol::Error::invalid_params()),
            };
          };
          respond_from_task(responder, result);
          Ok(())
        })
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: agent_client_protocol::schema::v1::KillTerminalRequest,
                  responder,
                  _connection| {
        term_kill.kill(request.terminal_id.0.as_ref());
        responder.respond(agent_client_protocol::schema::v1::KillTerminalResponse::new())
      },
      agent_client_protocol::on_receive_request!(),
    )
    .on_receive_request(
      async move |request: agent_client_protocol::schema::v1::ReleaseTerminalRequest,
                  responder,
                  _connection| {
        term_release.release(request.terminal_id.0.as_ref());
        responder.respond(agent_client_protocol::schema::v1::ReleaseTerminalResponse::new())
      },
      agent_client_protocol::on_receive_request!(),
    )
    .connect_with(transport, |connection: ConnectionTo<Agent>| async move {
      let capabilities = ClientCapabilities::new()
        .fs(
          FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true),
        )
        .terminal(true);
      let mut initialize_params = serde_json::to_value(
        InitializeRequest::new(ProtocolVersion::V1).client_capabilities(capabilities),
      )?;
      if let Some(capabilities) = initialize_params
        .get_mut("clientCapabilities")
        .and_then(serde_json::Value::as_object_mut)
      {
        capabilities.insert(
          "session".to_string(),
          serde_json::json!({ "compaction": {} }),
        );
      }
      let init: InitializeResponse = serde_json::from_value(
        connection
          .send_request(UntypedMessage::new("initialize", initialize_params)?)
          .block_task()
          .await?,
      )?;
      let info = AgentInitInfo {
        name: init.agent_info.as_ref().map(|i| i.name.clone()),
        version: init.agent_info.as_ref().map(|i| i.version.clone()),
        auth_methods: init
          .auth_methods
          .iter()
          .map(|m| AuthMethodInfo {
            id: auth_method_id(m).to_string(),
            name: auth_method_name(m).to_string(),
            description: auth_method_description(m).map(str::to_string),
            terminal_command: auth_method_terminal_command(m),
          })
          .collect(),
        supports_load_session: init.agent_capabilities.load_session,
        supports_images: init.agent_capabilities.prompt_capabilities.image,
        supports_steering: parse_steering_support(init.meta.as_ref()),
        session_id: None,
        available_modes: Vec::new(),
        current_mode_id: None,
        available_models: Vec::new(),
        current_model_id: None,
        config_options: Vec::new(),
      };
      let (session_id, modes, config_options) = match load_session.clone() {
        Some(id) if info.supports_load_session => {
          let sid = SessionId::new(id);
          replaying.store(true, Ordering::Relaxed);
          let loaded = connection
            .send_request(LoadSessionRequest::new(sid.clone(), cwd.clone()))
            .block_task()
            .await;
          replaying.store(false, Ordering::Relaxed);
          match loaded {
            Ok(response) => (sid, response.modes, response.config_options),
            // Agents often cannot restore sessions after a restart; fall back to a
            // fresh session instead of failing the whole connection. The local
            // transcript is kept by the host, only provider-side context is lost.
            Err(error) => {
              log::warn!("[agent] failed to load saved session, starting fresh: {error}");
              let response = connection
                .send_request(NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?;
              (
                response.session_id,
                response.modes,
                response.config_options,
              )
            }
          }
        }
        _ => {
          let response = connection
            .send_request(NewSessionRequest::new(cwd.clone()))
            .block_task()
            .await?;
          (
            response.session_id,
            response.modes,
            response.config_options,
          )
        }
      };
      let (available_modes, current_mode_id) = match modes {
        Some(state) => (state.available_modes, Some(state.current_mode_id)),
        None => (Vec::new(), None),
      };
      let config_options = config_options.unwrap_or_default();
      let model_state = model_state_from_config_options(&config_options);
      let model_config_id = model_state.as_ref().map(|state| state.config_id.clone());
      let (available_models, current_model_id) = model_state
        .map(|state| (state.available_models, Some(state.current_model_id)))
        .unwrap_or_default();
      let info_with_session = AgentInitInfo {
        session_id: Some(session_id.0.to_string()),
        available_modes,
        current_mode_id,
        available_models,
        current_model_id,
        config_options,
        ..info
      };

      let _ = ready_tx.send(Ok(info_with_session));

      use futures::FutureExt;

      let map_prompt_response = |response: std::result::Result<
        agent_client_protocol::schema::v1::PromptResponse,
        agent_client_protocol::Error,
      >| {
        response.map(|r| r.stop_reason).map_err(|e| {
          if e.code == agent_client_protocol::schema::v1::ErrorCode::AuthRequired {
            anyhow!("auth_required: {e}")
          } else {
            anyhow!("acp prompt error: {e}")
          }
        })
      };

      let mut prompt_counter = 0_u64;
      'outer: while let Ok(cmd) = cmd_rx.recv().await {
        match cmd {
          // A steer landing outside a turn: nothing to inject into.
          DriverCmd::Steer { reply, .. } => {
            let _ = reply.send(Ok(SteerOutcome::PromptRequired));
          }
          DriverCmd::Prompt { blocks, reply } => {
            prompt_counter = prompt_counter.wrapping_add(1);
            let prompt_id = prompt_counter;
            let prompt_started_at = Instant::now();
            if let Ok(mut last) = last_session_update.lock() {
              *last = None;
            }
            log::info!("[acp] prompt #{prompt_id} sent");
            let prompt_fut = connection
              .send_request(PromptRequest::new(session_id.clone(), blocks))
              .block_task()
              .fuse();
            futures::pin_mut!(prompt_fut);
            // Steers injected while this prompt runs; each waits for its own
            // stop reason without replacing the main prompt.
            let mut steers: futures::stream::FuturesUnordered<futures::future::BoxFuture<'_, _>> =
              futures::stream::FuturesUnordered::new();
            let mut response_opt = None;
            loop {
              if response_opt.is_some() && steers.is_empty() {
                break;
              }
              use futures::StreamExt as _;
              futures::select_biased! {
                next_cmd = cmd_rx.recv().fuse() => {
                  match next_cmd {
                    Ok(DriverCmd::Cancel) => {
                      log::info!("[acp] prompt #{prompt_id} cancel sent");
                      let _ = connection
                        .send_notification(CancelNotification::new(session_id.clone()));
                    }
                    Ok(DriverCmd::Stop) => {
                      let _ = reply.send(Err(anyhow!("agent driver stopping")));
                      break 'outer;
                    }
                    Ok(DriverCmd::Prompt { reply: other_reply, .. }) => {
                      let _ = other_reply.send(Err(anyhow!("another prompt in flight")));
                    }
                    Ok(DriverCmd::Steer { blocks, reply: steer_reply }) => {
                      let params = serde_json::json!({
                        "sessionId": session_id,
                        "prompt": blocks,
                        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
                      });
                      match agent_client_protocol::UntypedMessage::new(STEER_METHOD, params) {
                        Ok(msg) => {
                          let fut = connection.send_request(msg).block_task();
                          steers.push(Box::pin(async move { (steer_reply, fut.await) }));
                        }
                        Err(e) => {
                          let _ = steer_reply.send(Err(anyhow!("steer: {e}")));
                        }
                      }
                    }
                    Ok(DriverCmd::SetMode { mode_id, reply: set_reply }) => {
                      let r = connection
                        .send_request(SetSessionModeRequest::new(session_id.clone(), mode_id))
                        .block_task()
                        .await
                        .map(|_| ())
                        .map_err(|e| anyhow!("set_mode: {e}"));
                      let _ = set_reply.send(r);
                    }
                    Ok(DriverCmd::SetModel { model_id, reply: set_reply }) => {
                      let result = if let Some(config_id) = model_config_id.clone() {
                        connection
                          .send_request(SetSessionConfigOptionRequest::new(
                            session_id.clone(),
                            config_id,
                            model_id,
                          ))
                          .block_task()
                          .await
                          .map(|_| ())
                          .map_err(|error| anyhow!("set_model: {error}"))
                      } else {
                        Err(anyhow!("agent does not advertise a model configuration"))
                      };
                      let _ = set_reply.send(result);
                    }
                    Ok(DriverCmd::SetConfigOption { config_id, value, reply: set_reply }) => {
                      let r = connection
                        .send_request(SetSessionConfigOptionRequest::new(
                          session_id.clone(),
                          config_id,
                          value,
                        ))
                        .block_task()
                        .await
                        .map(|_| ())
                        .map_err(|e| anyhow!("set_config_option: {e}"));
                      let _ = set_reply.send(r);
                    }
                    Err(_) => {
                      let _ = reply.send(Err(anyhow!("agent driver closed")));
                      break 'outer;
                    }
                  }
                }
                steer_done = steers.select_next_some() => {
                  let (steer_reply, response): (
                    oneshot::Sender<Result<SteerOutcome>>,
                    std::result::Result<serde_json::Value, agent_client_protocol::Error>,
                  ) = steer_done;
                  let mapped = response
                    .map(|value| parse_steer_outcome(&value))
                    .map_err(|e| anyhow!("steer: {e}"));
                  let _ = steer_reply.send(mapped);
                }
                response = prompt_fut => {
                  let elapsed_ms = prompt_started_at.elapsed().as_millis();
                  let last_update = trace_last_session_update(&last_session_update);
                  let (last_update_kind, since_last_update_ms) = last_update
                    .map(|last| (last.kind, last.received_at.elapsed().as_millis().to_string()))
                    .unwrap_or(("none", "none".to_string()));
                  log::info!(
                    "[acp] prompt #{prompt_id} response received {} elapsed_ms={elapsed_ms} last_update={last_update_kind} since_last_update_ms={since_last_update_ms}",
                    prompt_response_log_label(&response),
                  );
                  response_opt = Some(response);
                },
              }
            }
            if let Some(response) = response_opt {
              let elapsed_ms = prompt_started_at.elapsed().as_millis();
              log::debug!("[acp] prompt #{prompt_id} reply delivered elapsed_ms={elapsed_ms}");
              let _ = reply.send(map_prompt_response(response));
            }
          }
          DriverCmd::Cancel => {
            log::info!("[acp] cancel sent while idle");
            let _ = connection.send_notification(CancelNotification::new(session_id.clone()));
          }
          DriverCmd::Stop => break,
          DriverCmd::SetMode { mode_id, reply } => {
            let r = connection
              .send_request(SetSessionModeRequest::new(session_id.clone(), mode_id))
              .block_task()
              .await
              .map(|_| ())
              .map_err(|e| anyhow!("set_mode: {e}"));
            let _ = reply.send(r);
          }
          DriverCmd::SetModel { model_id, reply } => {
            let result = if let Some(config_id) = model_config_id.clone() {
              connection
                .send_request(SetSessionConfigOptionRequest::new(
                  session_id.clone(),
                  config_id,
                  model_id,
                ))
                .block_task()
                .await
                .map(|_| ())
                .map_err(|error| anyhow!("set_model: {error}"))
            } else {
              Err(anyhow!("agent does not advertise a model configuration"))
            };
            let _ = reply.send(result);
          }
          DriverCmd::SetConfigOption {
            config_id,
            value,
            reply,
          } => {
            let r = connection
              .send_request(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                config_id,
                value,
              ))
              .block_task()
              .await
              .map(|_| ())
              .map_err(|e| anyhow!("set_config_option: {e}"));
            let _ = reply.send(r);
          }
        }
      }
      Ok(())
    })
    .await;

  if let Err(e) = result {
    log::warn!("[agent_acp] driver exited: {e}");
  }
  let _ = child.kill();
}

#[cfg(test)]
mod tests {
  use super::*;
  use agent_client_protocol::schema::v1::{PermissionOption, PermissionOptionId};
  use std::fs;

  fn opt(id: &str, kind: PermissionOptionKind) -> PermissionOption {
    PermissionOption::new(PermissionOptionId::new(id), id.to_string(), kind)
  }

  #[test]
  fn session_update_kind_names_updates_for_turn_diagnostics() {
    use agent_client_protocol::schema::v1::{
      ContentChunk, PromptResponse, ToolCall, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
    };

    let chunk = || ContentChunk::new(ContentBlock::Text(TextContent::new("x")));

    assert_eq!(
      session_update_kind(&AgentEvent::AgentMessageChunk(chunk())),
      "agent_message_chunk"
    );
    assert_eq!(
      session_update_kind(&AgentEvent::AgentThoughtChunk(chunk())),
      "agent_thought_chunk"
    );
    assert_eq!(
      session_update_kind(&AgentEvent::ToolCall(ToolCall::new(
        ToolCallId::new("tool"),
        "Run command".to_string(),
      ))),
      "tool_call"
    );
    assert_eq!(
      session_update_kind(&AgentEvent::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new("tool"),
        ToolCallUpdateFields::new(),
      ))),
      "tool_call_update"
    );
    assert_eq!(
      session_update_kind(&AgentEvent::CompactionUpdate(CompactionUpdate {
        compaction_id: "c1".to_string(),
        status: CompactionStatus::InProgress,
        summary: CompactionPatch::Omitted,
        error: CompactionPatch::Omitted,
      })),
      "compaction_update"
    );
    assert_eq!(
      prompt_response_log_label(&Ok(PromptResponse::new(StopReason::EndTurn))),
      "stop_reason=EndTurn"
    );
  }

  #[test]
  fn raw_compaction_updates_are_parsed_without_schema_support() {
    let event = agent_event_from_session_update_value(&serde_json::json!({
      "sessionUpdate": "compaction_update",
      "compactionId": "cmp_001",
      "status": "in_progress"
    }))
    .expect("compaction update");
    assert!(matches!(
      event,
      AgentEvent::CompactionUpdate(CompactionUpdate {
        compaction_id,
        status: CompactionStatus::InProgress,
        ..
      }) if compaction_id == "cmp_001"
    ));

    let event = agent_event_from_session_update_value(&serde_json::json!({
      "sessionUpdate": "compaction_summary_chunk",
      "compactionId": "cmp_001",
      "content": { "type": "text", "text": "summary" }
    }))
    .expect("compaction summary chunk");
    assert!(matches!(
      event,
      AgentEvent::CompactionSummaryChunk(CompactionSummaryChunk {
        compaction_id,
        content: ContentBlock::Text(_),
      }) if compaction_id == "cmp_001"
    ));
  }

  #[test]
  fn truncate_stderr_line_keeps_short_lines_and_caps_long_ones() {
    assert_eq!(truncate_stderr_line("short error"), "short error");

    let long = "x".repeat(STDERR_LINE_MAX_CHARS + 500);
    let truncated = truncate_stderr_line(&long);
    assert!(truncated.starts_with(&"x".repeat(STDERR_LINE_MAX_CHARS)));
    assert!(truncated.ends_with("[... 500 chars truncated]"));
  }

  #[test]
  fn strip_ansi_escapes_removes_sgr_sequences() {
    assert_eq!(
      ansi_text::strip_ansi_escapes("\u{1b}[31mError\u{1b}[0m: boom"),
      "Error: boom"
    );
  }

  #[test]
  fn launch_errors_carry_recent_stderr() {
    let buffer = Arc::new(Mutex::new(VecDeque::new()));
    push_stderr_line(&buffer, "first".to_string());
    push_stderr_line(&buffer, "second".to_string());

    let error = with_launch_stderr(anyhow!("launch failed"), &buffer).to_string();

    assert!(error.contains("launch failed"));
    assert!(error.contains("Last stderr:\nfirst\nsecond"));
  }

  fn availability_config(command: &str, cli_executable: Option<&str>) -> BackendConfig {
    BackendConfig::new("stub", command, Vec::new())
      .cli_executable(cli_executable)
      .install_hint("install it")
  }

  fn missing_binary(config: BackendConfig) -> Option<String> {
    match config.check_availability() {
      BackendAvailability::MissingBinary { command, .. } => Some(command),
      BackendAvailability::Ok => None,
    }
  }

  #[test]
  fn availability_reports_the_missing_agent_cli_behind_a_present_adapter() {
    let present = std::env::current_exe().expect("current exe");
    let present = present.to_str().expect("utf-8 exe path");

    assert_eq!(missing_binary(availability_config(present, None)), None);
    assert_eq!(
      missing_binary(availability_config(
        present,
        Some("reviu-missing-agent-cli")
      )),
      Some("reviu-missing-agent-cli".to_string())
    );
  }

  #[test]
  fn availability_reports_the_adapter_command_first() {
    assert_eq!(
      missing_binary(availability_config(
        "reviu-missing-adapter",
        Some("reviu-missing-agent-cli")
      )),
      Some("reviu-missing-adapter".to_string())
    );
  }

  #[test]
  fn steering_support_is_read_from_the_initialize_meta() {
    let advertised = serde_json::json!({ "steering": { "supported": true } })
      .as_object()
      .cloned()
      .expect("object");
    assert!(parse_steering_support(Some(&advertised)));

    let declined = serde_json::json!({ "steering": { "supported": false } })
      .as_object()
      .cloned()
      .expect("object");
    assert!(!parse_steering_support(Some(&declined)));

    let unrelated = serde_json::json!({ "goal": { "version": 1 } })
      .as_object()
      .cloned()
      .expect("object");
    assert!(!parse_steering_support(Some(&unrelated)));

    assert!(!parse_steering_support(None));
  }

  #[test]
  fn terminal_auth_keeps_the_backend_args_ahead_of_its_own() {
    let auth = TerminalAuthCommand {
      command: None,
      args: vec!["--terminal-login".into()],
      env: vec![("PI_TOKEN".into(), "a b".into())],
    };
    let config = BackendConfig::new("Pi", "npx", vec!["-y".into(), "pi-acp@0.0.33".into()]);

    assert_eq!(
      auth.to_shell_string(&config.command, &config.args),
      "PI_TOKEN='a b' npx -y pi-acp@0.0.33 --terminal-login"
    );
  }

  #[test]
  fn terminal_auth_quotes_an_installed_agent_path() {
    let auth = TerminalAuthCommand {
      command: None,
      args: vec!["auth".into()],
      env: Vec::new(),
    };
    assert_eq!(
      auth.to_shell_string(
        "/Users/me/Library/Application Support/reviu/agents/opencode/v_2/opencode",
        &["acp".into()]
      ),
      "'/Users/me/Library/Application Support/reviu/agents/opencode/v_2/opencode' acp auth"
    );
  }

  #[test]
  fn meta_terminal_auth_uses_its_own_command() {
    let method = AuthMethod::Agent(
      agent_client_protocol::schema::v1::AuthMethodAgent::new("claude-login", "Claude login").meta(
        serde_json::json!({
          "terminal-auth": {
            "command": "claude",
            "args": ["login"],
            "env": { "CLAUDE_CONFIG_DIR": "/tmp/claude" }
          }
        })
        .as_object()
        .cloned()
        .expect("meta object"),
      ),
    );
    let auth = auth_method_terminal_command(&method).expect("terminal auth");

    assert_eq!(
      auth.to_shell_string("npx", &["-y".into(), "claude-agent-acp".into()]),
      "CLAUDE_CONFIG_DIR=/tmp/claude claude login"
    );
  }

  #[test]
  fn overriding_the_command_drops_the_agent_cli_requirement() {
    let config = BackendConfig::new("Pi", "npx", vec!["-y".into(), "pi-acp@0.0.33".into()])
      .cli_executable(Some("pi"))
      .with_command("stub_agent");
    assert_eq!(config.cli_executable, None);
    assert!(config.args.is_empty());
  }

  #[test]
  fn parse_command_simple() {
    let (cmd, args) = parse_command_string("npx -y package").unwrap();
    assert_eq!(cmd, PathBuf::from("npx"));
    assert_eq!(args, vec!["-y", "package"]);
  }

  #[test]
  fn parse_command_quoted() {
    let (cmd, args) = parse_command_string(r#"my-cmd "arg with space" other"#).unwrap();
    assert_eq!(cmd, PathBuf::from("my-cmd"));
    assert_eq!(args, vec!["arg with space", "other"]);
  }

  #[test]
  fn parse_command_empty() {
    assert!(parse_command_string("").is_err());
  }

  #[test]
  fn permission_prefers_allow_once() {
    let options = vec![
      opt("reject", PermissionOptionKind::RejectOnce),
      opt("allow-always", PermissionOptionKind::AllowAlways),
      opt("allow", PermissionOptionKind::AllowOnce),
    ];
    let chosen = pick_default_permission_option(&options).unwrap();
    assert_eq!(chosen.0.as_ref(), "allow");
  }

  #[test]
  fn permission_falls_back_to_allow_always() {
    let options = vec![
      opt("reject", PermissionOptionKind::RejectOnce),
      opt("allow-always", PermissionOptionKind::AllowAlways),
    ];
    let chosen = pick_default_permission_option(&options).unwrap();
    assert_eq!(chosen.0.as_ref(), "allow-always");
  }

  #[test]
  fn permission_cancels_when_no_allow_option() {
    let options = vec![
      opt("reject", PermissionOptionKind::RejectOnce),
      opt("reject-always", PermissionOptionKind::RejectAlways),
    ];
    assert!(pick_default_permission_option(&options).is_none());
  }

  #[test]
  fn permission_empty_options_cancels() {
    assert!(pick_default_permission_option(&[]).is_none());
  }

  #[test]
  fn sandbox_allows_path_inside_root() {
    let tmp = tempdir();
    let file = tmp.join("inside.txt");
    fs::write(&file, "x").unwrap();
    let resolved = validate_path_in_root(&file, &tmp).unwrap();
    assert!(resolved.starts_with(tmp.canonicalize().unwrap()));
  }

  #[test]
  fn sandbox_allows_nonexistent_file_with_existing_parent() {
    let tmp = tempdir();
    let new_file = tmp.join("subdir").join("new.txt");
    fs::create_dir_all(new_file.parent().unwrap()).unwrap();
    let resolved = validate_path_in_root(&new_file, &tmp).unwrap();
    assert!(resolved.starts_with(tmp.canonicalize().unwrap()));
  }

  #[test]
  fn sandbox_blocks_path_outside_root() {
    let tmp = tempdir();
    let outside = std::env::temp_dir().join("totally-outside-reviu-test.txt");
    fs::write(&outside, "x").unwrap();
    let err = validate_path_in_root(&outside, &tmp);
    let _ = fs::remove_file(&outside);
    assert!(err.is_err());
  }

  #[test]
  fn sandbox_blocks_dotdot_escape() {
    let tmp = tempdir();
    let escape = tmp.join("..").join("escape.txt");
    let err = validate_path_in_root(&escape, &tmp);
    assert!(err.is_err());
  }

  /// Two fixtures created in the same clock tick would otherwise share a directory.
  static TEMP_DIR_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

  fn tempdir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .expect("system clock before unix epoch")
      .as_nanos();
    let unique = TEMP_DIR_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
      "reviu-agent-acp-test-{}-{nanos}-{unique}",
      std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
  }
}
