pub mod omp;

use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

pub struct Project {
    pub name: String,
    pub session_dir: PathBuf,
    pub branch: Option<String>,
}

pub enum Command {
    Abort,
    NewSession,
    SetThinkingLevel(&'static str),
    SetModel { provider: &'static str, model: &'static str },
    Prompt { id: String, message: String },
    GetState { id: Option<String> },
    GetStats,
    GetHistoryPage { cursor: Option<Value> },
    GetHistory,
    GetSubagents,
    SetSessionName(String),
    Subscribe,
    OpenSession(PathBuf),
    UiReply(UiReply),
}
pub struct UiReply {
    pub id: Value,
    pub result: Value,
}

#[derive(Debug)]
pub struct TaskUpdate {
    pub id: String,
    pub index: usize,
    pub running: bool,
    pub label: String,
    pub named: bool,
    pub cost: Option<f64>,
    pub parent_tool_call_id: Option<String>,
}

#[derive(Debug)]
pub struct Job {
    pub id: String,
    pub running: bool,
    pub command: bool,
    pub label: Option<String>,
}

#[derive(Debug)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: String,
    pub args: Value,
    pub intent: Option<String>,
}

#[derive(Debug)]
pub struct ToolResult {
    pub id: Option<String>,
    pub name: String,
    pub failed: bool,
    // Rich result content remains JSON because transcript renderers inspect tool-specific details.
    pub content: Value,
    pub started_job: Option<String>,
    pub jobs: Vec<Job>,
    pub todos: Option<Value>,
}

#[derive(Debug)]
pub enum Delta {
    ThinkingStart,
    Thinking(String),
    ThinkingEnd(Option<String>),
    Text(String),
    TextEnd,
}

#[derive(Debug)]
pub enum MessageKind {
    Assistant,
    TaskResult { parent_call_id: Option<String> },
    Other,
}

#[derive(Debug)]
pub enum Update {
    Ready,
    Task(TaskUpdate),
    SubagentToolStart { agent_id: String, call: ToolCall },
    SubagentToolEnd { agent_id: String, result: ToolResult },
    PromptFinished { status: Option<String>, error: Option<String>, settled: bool },
    SessionSettled,
    AgentStarted,
    CompactionStarted { action: String, reason: String },
    CompactionFinished { action: String, aborted: bool, skipped: bool, error: Option<String>, result: Value, retry: bool },
    CommandOutput(String),
    AsyncJobsDelivered(Vec<Job>),
    AssistantStarted(Value),
    MessageDelta { id: Option<Value>, delta: Delta },
    MessageEnded { id: Option<Value>, kind: MessageKind, usage: Option<Value> },
    ToolStarted(ToolCall),
    ToolFinished(ToolResult),
    StateChanged,
    // UI requests use the dialog module's select/confirm/input/editor schema.
    UiRequest(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyKind {
    OpenSession, NewSession, SetSessionName, State, Stats, HistoryPage,
    History, Subagents, Subscribe, SetModel, SetThinkingLevel, Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    StaleHistory,
    SessionBusy,
    HistoryPagingUnsupported,
    Other,
}

#[derive(Debug)]
pub struct SessionState {
    pub id: Option<Value>,
    pub name: Option<String>,
    pub has_pending_async: bool,
    pub is_compacting: bool,
    pub is_settled: Option<bool>,
    pub todos: Option<Value>,
    // Canonical statusline data; adapters fill model/contextUsage/thinkingLevel fields.
    pub display: Value,
}

#[derive(Debug)]
pub enum Response {
    OpenSession { resumed: bool, cancelled: bool },
    NewSession { cancelled: bool },
    SessionNamed,
    State { request_id: Option<String>, state: SessionState },
    Stats(Value),
    HistoryPage { messages: Vec<Value>, cursor: Option<Value> },
    History(Vec<Value>),
    Subagents(Vec<TaskUpdate>),
    Subscribed,
    ConfigurationChanged,
    Other,
    Error { kind: ReplyKind, failure: Failure, message: Value, request_id: Option<String> },
}

#[derive(Debug)]
pub enum BackendEvent {
    Update(Update),
    Response(Response),
    Stderr(String),
    Exited(i32),
    Failed(String),
}

pub enum Backend {
    Omp(omp::Backend),
}

impl Backend {
    pub fn project(cwd: &Path, home: &Path) -> Project {
        let (name, session_dir, branch) = omp::project_session(cwd, home);
        Project { name, session_dir, branch }
    }

    pub async fn start(cwd: &Path, project: &Project, width: usize, events: mpsc::Sender<BackendEvent>) -> Result<Self> {
        Ok(Self::Omp(omp::Backend::start(cwd, &project.session_dir, width, events).await?))
    }

    pub async fn send(&mut self, command: Command) -> Result<()> {
        match self { Self::Omp(backend) => backend.send(command).await }
    }

    pub fn request_stop(&mut self) -> Result<()> {
        match self { Self::Omp(backend) => backend.request_stop() }
    }

    pub async fn stop(&mut self) -> Result<()> {
        match self { Self::Omp(backend) => backend.stop().await }
    }
}
