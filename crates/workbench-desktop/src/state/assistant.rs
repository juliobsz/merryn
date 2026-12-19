//! The AI assistant of the open project.
//!
//! - Provider, base URL, model and per-tool permissions are preferences
//!   (`SettingsData::assistant`). The API key is stored only in the OS
//!   credential store, read at the moment of each provider request and never
//!   kept in this state, the settings file or the project.
//! - Conversations are tool-store documents (`assistant.conversations/<id>`):
//!   the provider messages, which resume the conversation, and the transcript
//!   the page shows. Tool results in the messages are redacted by the core.
//! - A send builds a `workbench_core::assistant::Assistant` from the saved
//!   messages on the Tokio worker, queues the prompt and, before the first
//!   send of a conversation (or on demand), stops in [`Phase::Review`] with
//!   the exact outbound body. Each provider round is one task, so tool calls
//!   show up as they happen; `ask` tools stop in [`Phase::Approval`].
//! - Replies are revealed progressively (the provider API is not streamed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use workbench_core::CredentialStore;
use workbench_core::assistant::{
    Assistant, PendingApproval, Permission, Policy, Provider, Tools, Turn, definitions,
};

use super::send_to::SentItem;
use super::{AppState, ToastLevel};
use crate::pages::PageId;
use crate::settings::{AssistantSettings, ProviderKind};

pub(crate) const COLLECTION: &str = "assistant.conversations";
/// Characters revealed per frame of the progressive reveal (at least).
const REVEAL_MIN_STEP: usize = 12;
const REVEAL_FRAME: Duration = Duration::from_millis(16);
/// Send-to items kept as context.
const MAX_CONTEXT: usize = 8;

/// Credential store reference of a provider's API key.
fn key_reference(settings: &AssistantSettings) -> String {
    use sha2::{Digest, Sha256};
    let url = endpoint(settings)
        .map(|u| u.to_string())
        .unwrap_or_default();
    format!(
        "workbench.assistant.{:?}.{:x}",
        settings.provider,
        Sha256::digest(url)
    )
}

/// Full endpoint URL for `settings`.
pub(crate) fn endpoint(settings: &AssistantSettings) -> Result<url::Url, String> {
    let kind = settings.provider;
    let base = settings.base_url.trim();
    let base = if base.is_empty() {
        kind.default_base_url()
    } else {
        base
    };
    let base = base.trim_end_matches('/');
    let full = if base.ends_with(kind.endpoint_path()) {
        base.to_string()
    } else {
        format!("{base}{}", kind.endpoint_path())
    };
    let url = url::Url::parse(&full).map_err(|e| format!("Invalid base URL: {e}"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Remove credentials, query parameters and fragments from the base URL.".into());
    }
    let loopback = url
        .host_str()
        .map(|h| h.trim_matches(['[', ']']))
        .and_then(|h| h.parse::<std::net::IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        _ => Err("Use HTTPS, or plain HTTP to a loopback IP address only.".into()),
    }
}

pub(crate) fn provider(settings: &AssistantSettings) -> Result<Provider, String> {
    let url = endpoint(settings)?;
    let model = settings.model.trim();
    if model.is_empty() {
        return Err("Choose a model.".into());
    }
    Ok(match settings.provider {
        ProviderKind::Anthropic => Provider {
            endpoint: url,
            model: model.into(),
            ..Provider::default()
        },
        ProviderKind::OpenAi => Provider::openai(url, model),
    })
}

/// The policy for `overrides`, ignoring unknown tool names.
pub(crate) fn policy(overrides: &std::collections::BTreeMap<String, Permission>) -> Policy {
    let tools = definitions();
    let known: std::collections::BTreeMap<String, Permission> = overrides
        .iter()
        .filter(|(name, _)| tools.iter().any(|d| d["name"] == name.as_str()))
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    Policy::try_from(known).unwrap_or_default()
}

/// Tools the model may call, with their description and effective
/// permission.
pub(crate) fn tool_permissions(settings: &AssistantSettings) -> Vec<(String, String, Permission)> {
    let policy = policy(&settings.permissions);
    definitions()
        .into_iter()
        .map(|d| {
            let name = d["name"].as_str().unwrap_or_default().to_string();
            let description = d["description"].as_str().unwrap_or_default().to_string();
            let permission = policy.permission(&name);
            (name, description, permission)
        })
        .collect()
}

/// What happened to a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// Allowed by the policy and run without asking.
    Ran,
    /// Waiting for the user.
    Pending,
    Approved,
    Denied,
    Failed,
}

/// One item of a conversation as the page shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        text: String,
        /// The exchange a quick action was about, e.g. `GET https://… · #12`.
        #[serde(default)]
        context: Option<String>,
    },
    Assistant {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        /// Pretty-printed JSON arguments.
        arguments: String,
        outcome: ToolOutcome,
    },
    Error {
        text: String,
    },
}

/// A saved conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub provider: ProviderKind,
    pub model: String,
    #[serde(default)]
    pub endpoint: String,
    /// Provider messages; resume the conversation with them.
    #[serde(default)]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub transcript: Vec<Entry>,
}

/// A prompt the user asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    Text(String),
    /// Explain a stored exchange (read with redacted headers by the core).
    Explain {
        exchange: i64,
        label: String,
    },
    /// Summarize an endpoint from recent matching history.
    Summarize {
        authority: String,
        path: String,
        label: String,
    },
    /// Rewrite a body without sending anything.
    Rewrite {
        body: String,
        instruction: String,
        label: String,
    },
}

impl Prompt {
    fn display(&self) -> (String, Option<String>) {
        match self {
            Prompt::Text(text) => (text.clone(), None),
            Prompt::Explain { label, .. } => (
                "Explain this request and response.".into(),
                Some(label.clone()),
            ),
            Prompt::Summarize { label, .. } => (
                "Summarize this endpoint's behaviour.".into(),
                Some(label.clone()),
            ),
            Prompt::Rewrite {
                instruction, label, ..
            } => (
                format!("Rewrite the request body: {instruction}"),
                Some(label.clone()),
            ),
        }
    }
}

/// Where the current send is.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Idle,
    /// Building the prompt (reading the exchange for a quick action).
    Preparing,
    /// The exact outbound request, waiting for the user to send it.
    Review(OutboundPreview),
    /// A provider request or a tool call is running.
    Waiting(String),
    /// An `ask` tool call waiting for approval.
    Approval(PendingApproval),
}

/// What the next provider request will contain. The body is the exact
/// UTF-8 payload; the key header is shown masked.
#[derive(Clone, Debug, PartialEq)]
pub struct OutboundPreview {
    pub method: &'static str,
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl OutboundPreview {
    fn new(settings: &AssistantSettings, body: String) -> Self {
        let endpoint = endpoint(settings)
            .map(|u| u.to_string())
            .unwrap_or_default();
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        match settings.provider {
            ProviderKind::Anthropic => {
                headers.push(("anthropic-version".into(), "2023-06-01".into()));
                headers.push((
                    "x-api-key".into(),
                    "•••••••• (from the OS credential store)".into(),
                ));
            }
            ProviderKind::OpenAi => headers.push((
                "Authorization".into(),
                "Bearer •••••••• (from the OS credential store)".into(),
            )),
        }
        Self {
            method: "POST",
            endpoint,
            headers,
            body,
        }
    }

    /// The body formatted for reading.
    pub fn pretty_body(&self) -> String {
        // The user's traffic comes before the longer tool schemas. Copy
        // still uses the original bytes, including the original field order.
        serde_json::from_str::<Value>(&self.body)
            .and_then(|mut v| {
                if let Some(fields) = v.as_object_mut() {
                    fields.sort_keys();
                }
                serde_json::to_string_pretty(&v)
            })
            .unwrap_or_else(|_| self.body.clone())
    }
}

/// The reply being revealed: entry index and characters shown so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reveal {
    pub entry: usize,
    pub shown: usize,
}

#[derive(Default)]
pub(crate) struct AssistantState {
    /// Conversations of the open project, newest first.
    pub(crate) conversations: Vec<Conversation>,
    /// Shown conversation; `None` is a new, unsaved one.
    pub(crate) active: Option<String>,
    pub(crate) phase: Phase,
    pub(crate) load_error: Option<String>,
    /// Whether the current provider has a key in the credential store.
    pub(crate) key_present: Option<bool>,
    pub(crate) reveal: Option<Reveal>,
    /// Exchanges sent here from other pages, newest last.
    pub(crate) context: Vec<Arc<SentItem>>,
    /// The context item quick actions use.
    pub(crate) selected_context: Option<usize>,
    /// Composer text to put back after a cancelled review.
    pub(crate) restore_draft: Option<String>,
    /// Bumped when the transcript changes on its own.
    pub(crate) revision: u64,
    /// The conversation under way (kept across review and approval).
    live: Option<Assistant>,
    /// Messages before the send under way, restored when it fails.
    rollback: Option<Vec<Value>>,
    /// The prompt under way, for retry.
    pub(crate) last_prompt: Option<Prompt>,
    tools: Option<(workbench_core::EngineHandle, Tools)>,
    /// Invalidates tasks of a previous project or conversation.
    epoch: u64,
    writer: DocWriter,
    worker: Option<tokio::task::AbortHandle>,
    reveal_task: Option<Task<()>>,
}

impl AssistantState {
    pub(crate) fn conversation(&self) -> Option<&Conversation> {
        let id = self.active.as_deref()?;
        self.conversations.iter().find(|c| c.id == id)
    }

    fn conversation_mut(&mut self) -> Option<&mut Conversation> {
        let id = self.active.clone()?;
        self.conversations.iter_mut().find(|c| c.id == id)
    }

    pub(crate) fn transcript(&self) -> &[Entry] {
        self.conversation().map_or(&[], |c| c.transcript.as_slice())
    }

    pub(crate) fn busy(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    pub(crate) fn selected_item(&self) -> Option<&Arc<SentItem>> {
        self.selected_context.and_then(|i| self.context.get(i))
    }

    /// Text of entry `index` as currently revealed.
    pub(crate) fn visible_text<'a>(&self, index: usize, text: &'a str) -> &'a str {
        match self.reveal {
            Some(r) if r.entry == index && r.shown < text.len() => {
                &text[..text.floor_char_boundary(r.shown)]
            }
            _ => text,
        }
    }
}

/// Writes conversation documents off the UI thread; the newest version of
/// each document always lands last.
#[derive(Clone, Default)]
struct DocWriter {
    latest: Arc<Mutex<HashMap<String, Option<String>>>>,
    lock: Arc<Mutex<()>>,
}

impl DocWriter {
    fn put(
        &self,
        store: workbench_core::ToolStore,
        id: String,
        json: Option<String>,
        cx: &mut Context<AppState>,
    ) {
        self.latest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone(), json);
        let this = self.clone();
        let owner = self.latest.clone();
        let write = cx.background_executor().spawn(async move {
            let _guard = this.lock.lock().unwrap_or_else(|p| p.into_inner());
            let next = this
                .latest
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            match next {
                Some(Some(json)) => store
                    .put_raw(COLLECTION, &id, &json)
                    .map_err(|e| e.to_string()),
                Some(None) => store
                    .delete(COLLECTION, &id)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                None => Ok(()),
            }
        });
        cx.spawn(async move |this, cx| {
            if let Err(err) = write.await {
                this.update(cx, |this, cx| {
                    if Arc::ptr_eq(&this.assistant.writer.latest, &owner) {
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not update the saved conversation: {err}"),
                            cx,
                        );
                    }
                })
                .ok();
            }
        })
        .detach();
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn title_of(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let mut title: String = line.chars().take(48).collect();
    if line.chars().count() > 48 {
        title.push('…');
    }
    if title.is_empty() {
        "New conversation".into()
    } else {
        title
    }
}

/// Transcript entries for provider messages added since the last step.
fn entries_for(messages: &[Value], policy: &Policy) -> Vec<Entry> {
    let mut out = Vec::new();
    for m in messages {
        if m["role"] != "assistant" {
            continue;
        }
        let mut text = String::new();
        let mut tool = |id: &Value, name: &Value, args: Value| {
            let name = name.as_str().unwrap_or_default().to_string();
            let outcome = match policy.permission(&name) {
                Permission::Ask => ToolOutcome::Pending,
                Permission::Deny => ToolOutcome::Failed,
                Permission::Allow => ToolOutcome::Ran,
            };
            out.push(Entry::Tool {
                id: id.as_str().unwrap_or_default().to_string(),
                arguments: serde_json::to_string_pretty(&args).unwrap_or_default(),
                name,
                outcome,
            });
        };
        if let Some(blocks) = m["content"].as_array() {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => text.push_str(b["text"].as_str().unwrap_or_default()),
                    Some("tool_use") => tool(&b["id"], &b["name"], b["input"].clone()),
                    _ => {}
                }
            }
        } else if let Some(t) = m["content"].as_str() {
            text.push_str(t);
        }
        if let Some(calls) = m["tool_calls"].as_array() {
            for c in calls {
                let args = c["function"]["arguments"]
                    .as_str()
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or(Value::Null);
                tool(&c["id"], &c["function"]["name"], args);
            }
        }
        if !text.trim().is_empty() {
            // Text before tool calls reads better above them.
            let at = out
                .iter()
                .position(|e| matches!(e, Entry::Tool { .. }))
                .unwrap_or(out.len());
            out.insert(
                at,
                Entry::Assistant {
                    text: text.trim().to_string(),
                },
            );
        }
    }
    out
}

/// Marks tool calls whose results came back as errors.
fn mark_failures(transcript: &mut [Entry], messages: &[Value]) {
    let mut failed = Vec::new();
    for m in messages {
        if let Some(blocks) = m["content"].as_array() {
            for b in blocks {
                if b["type"] == "tool_result" && b["is_error"] == true {
                    failed.push(b["tool_use_id"].as_str().unwrap_or_default().to_string());
                }
            }
        }
    }
    for entry in transcript.iter_mut() {
        if let Entry::Tool { id, outcome, .. } = entry
            && *outcome == ToolOutcome::Ran
            && failed.contains(id)
        {
            *outcome = ToolOutcome::Failed;
        }
    }
}

type StepResult = (Assistant, Result<Turn, String>);

impl AppState {
    /// Forgets the project's conversations (a project job is starting).
    pub(crate) fn reset_assistant(&mut self) {
        let a = &mut self.assistant;
        a.epoch += 1;
        if let Some(worker) = a.worker.take() {
            worker.abort();
        }
        a.conversations.clear();
        a.active = None;
        a.phase = Phase::Idle;
        a.live = None;
        a.rollback = None;
        a.tools = None;
        a.reveal = None;
        a.reveal_task = None;
        a.context.clear();
        a.last_prompt = None;
        a.restore_draft = None;
        a.writer = Default::default();
        a.selected_context = None;
        a.load_error = None;
        a.revision += 1;
    }

    /// Reads the open project's conversations.
    pub(crate) fn load_assistant(&mut self) {
        self.reset_assistant();
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        match store.list::<Conversation>(COLLECTION) {
            Ok(docs) => {
                let mut list: Vec<Conversation> = docs.into_iter().map(|(_, c)| c).collect();
                list.sort_by_key(|c| std::cmp::Reverse(c.updated_ms));
                self.assistant.active = list.first().map(|c| c.id.clone());
                self.assistant.conversations = list;
            }
            Err(err) => {
                self.assistant.load_error = Some(format!("Could not read conversations: {err}"))
            }
        }
    }

    fn credential_store(&self) -> Arc<dyn CredentialStore> {
        self.core.credential_store().clone()
    }

    /// Re-reads whether the current provider has a stored key.
    pub(crate) fn refresh_key_presence(&mut self) {
        let reference = key_reference(&self.settings.data.assistant);
        self.assistant.key_present = Some(
            self.credential_store()
                .get(&reference)
                .is_ok_and(|k| !k.is_empty()),
        );
    }

    /// Stores the provider's API key in the OS credential store.
    pub fn save_assistant_key(&mut self, key: &str, cx: &mut Context<Self>) {
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        let provider = self.settings.data.assistant.provider;
        match self.credential_store().put(
            &key_reference(&self.settings.data.assistant),
            key.as_bytes(),
        ) {
            Ok(()) => {
                self.assistant.key_present = Some(true);
                self.toast(
                    ToastLevel::Success,
                    format!(
                        "{} API key saved in the OS credential store.",
                        provider.label()
                    ),
                    cx,
                );
            }
            Err(err) => self.toast(
                ToastLevel::Error,
                format!("Could not store the API key: {err}"),
                cx,
            ),
        }
    }

    pub fn forget_assistant_key(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self
            .credential_store()
            .delete(&key_reference(&self.settings.data.assistant))
        {
            return self.toast(
                ToastLevel::Error,
                format!("Could not remove the key: {err}"),
                cx,
            );
        }
        self.assistant.key_present = Some(false);
        self.toast(ToastLevel::Info, "API key removed.", cx);
    }

    /// Changes the provider settings and saves them.
    pub fn edit_assistant_settings(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AssistantSettings),
    ) {
        if self.assistant.busy() {
            return;
        }
        let before = self.settings.data.assistant.clone();
        f(&mut self.settings.data.assistant);
        self.settings.save();
        if before.provider != self.settings.data.assistant.provider
            || before.base_url != self.settings.data.assistant.base_url
        {
            self.refresh_key_presence();
        }
        if before.permissions != self.settings.data.assistant.permissions {
            self.assistant.tools = None;
        }
        cx.notify();
    }

    pub fn set_tool_permission(
        &mut self,
        tool: &str,
        permission: Permission,
        cx: &mut Context<Self>,
    ) {
        let tool = tool.to_string();
        self.edit_assistant_settings(cx, |s| {
            let default = policy(&Default::default()).permission(&tool);
            if permission == default {
                s.permissions.remove(&tool);
            } else {
                s.permissions.insert(tool, permission);
            }
        });
    }

    pub(super) fn assistant_tools(&mut self) -> Option<Tools> {
        if let Some((engine, tools)) = &self.assistant.tools
            && !engine.is_stopped()
        {
            return Some(tools.clone());
        }
        let engine = self.engine()?;
        let tools = Tools::new(
            engine.clone(),
            policy(&self.settings.data.assistant.permissions),
        );
        self.assistant.tools = Some((engine, tools.clone()));
        Some(tools)
    }

    /// Takes exchanges other pages sent to the assistant.
    pub(crate) fn assistant_take_inbox(&mut self, cx: &mut Context<Self>) {
        let items = self.inbox.take(PageId::Assistant);
        if items.is_empty() {
            return;
        }
        let a = &mut self.assistant;
        a.context.extend(items);
        let overflow = a.context.len().saturating_sub(MAX_CONTEXT);
        a.context.drain(..overflow);
        a.selected_context = Some(a.context.len() - 1);
        cx.notify();
    }

    pub fn assistant_select_context(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        self.assistant.selected_context = index.filter(|i| *i < self.assistant.context.len());
        cx.notify();
    }

    pub fn assistant_remove_context(&mut self, index: usize, cx: &mut Context<Self>) {
        let a = &mut self.assistant;
        if index < a.context.len() {
            a.context.remove(index);
        }
        a.selected_context = (!a.context.is_empty()).then(|| a.context.len() - 1);
        cx.notify();
    }

    /// Starts a new, empty conversation.
    pub fn assistant_new_conversation(&mut self, cx: &mut Context<Self>) {
        if self.assistant.busy() {
            return;
        }
        self.assistant.last_prompt = None;
        self.assistant.active = None;
        self.assistant.reveal = None;
        self.assistant.revision += 1;
        cx.notify();
    }

    pub fn assistant_open(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.assistant.busy() {
            return;
        }
        if self.assistant.conversations.iter().any(|c| c.id == id) {
            self.assistant.last_prompt = None;
            self.assistant.active = Some(id.to_string());
            self.assistant.reveal = None;
            self.assistant.revision += 1;
            cx.notify();
        }
    }

    pub fn assistant_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.assistant.busy() && self.assistant.active.as_deref() == Some(id) {
            return;
        }
        self.assistant.conversations.retain(|c| c.id != id);
        if self.assistant.active.as_deref() == Some(id) {
            self.assistant.last_prompt = None;
            self.assistant.active = self.assistant.conversations.first().map(|c| c.id.clone());
        }
        match self.core.tool_store() {
            Ok(store) => self.assistant.writer.put(store, id.to_string(), None, cx),
            Err(err) => self.toast(
                ToastLevel::Error,
                format!("Could not delete the saved conversation: {err}"),
                cx,
            ),
        }
        self.assistant.revision += 1;
        cx.notify();
    }

    fn save_conversation(&mut self, cx: &mut Context<Self>) {
        let Some(conv) = self.assistant.conversation().cloned() else {
            return;
        };
        let result = self
            .core
            .tool_store()
            .map_err(|err| err.to_string())
            .and_then(|store| {
                serde_json::to_string(&conv)
                    .map(|json| (store, json))
                    .map_err(|err| err.to_string())
            });
        match result {
            Ok((store, json)) => self.assistant.writer.put(store, conv.id, Some(json), cx),
            Err(err) => self.toast(
                ToastLevel::Error,
                format!("Could not save the conversation: {err}"),
                cx,
            ),
        }
    }

    /// Why sending is not possible now, if it is not.
    pub(crate) fn assistant_blocker(&self) -> Option<String> {
        if !self.project_open() {
            return Some("Open a project to use the assistant.".into());
        }
        if let Err(err) = provider(&self.settings.data.assistant) {
            return Some(err);
        }
        if self.assistant.key_present != Some(true) {
            return Some(format!(
                "Add your {} API key in the provider settings.",
                self.settings.data.assistant.provider.label()
            ));
        }
        if let Some(conv) = self.assistant.conversation()
            && conv.provider != self.settings.data.assistant.provider
            && !conv.messages.is_empty()
        {
            return Some(format!(
                "This conversation uses {}. Start a new conversation to switch provider.",
                conv.provider.label()
            ));
        }
        None
    }

    /// Queues `prompt`, then shows the outbound preview (before the first
    /// send of a conversation, or when `review`) or sends right away.
    pub fn assistant_send(&mut self, prompt: Prompt, review: bool, cx: &mut Context<Self>) {
        if self.assistant.busy() {
            return;
        }
        if let Some(reason) = self.assistant_blocker() {
            self.toast(ToastLevel::Warning, reason, cx);
            return;
        }
        let settings = self.settings.data.assistant.clone();
        let (Ok(provider), Some(tools)) = (provider(&settings), self.assistant_tools()) else {
            self.toast(ToastLevel::Error, "The assistant is not available.", cx);
            return;
        };
        let (text, context) = prompt.display();
        // A new conversation is created with its first prompt.
        if self.assistant.conversation().is_none() {
            let now = now_ms();
            let id = super::automation::new_doc_id("chat");
            self.assistant.conversations.insert(
                0,
                Conversation {
                    id: id.clone(),
                    title: match &prompt {
                        Prompt::Explain { exchange, .. } => format!("Explain exchange #{exchange}"),
                        Prompt::Summarize { path, .. } => title_of(&format!("Summary of {path}")),
                        Prompt::Rewrite { instruction, .. } => title_of(instruction),
                        Prompt::Text(_) => title_of(&text),
                    },
                    created_ms: now,
                    updated_ms: now,
                    provider: settings.provider,
                    model: settings.model.clone(),
                    endpoint: provider.endpoint.to_string(),
                    messages: vec![],
                    transcript: vec![],
                },
            );
            self.assistant.active = Some(id);
        }
        let conv = self
            .assistant
            .conversation_mut()
            .expect("active conversation");
        let messages = conv.messages.clone();
        let first = messages.is_empty() || conv.endpoint != provider.endpoint.as_str();
        conv.transcript.push(Entry::User { text, context });
        conv.updated_ms = now_ms();
        conv.model = settings.model.clone();
        self.assistant.rollback = Some(messages.clone());
        self.assistant.last_prompt = Some(prompt.clone());
        self.assistant.phase = Phase::Preparing;
        self.assistant.reveal = None;
        self.assistant.revision += 1;
        cx.notify();
        let job = super::automation::runtime().spawn(async move {
            let mut assistant = Assistant::resume(provider, tools, messages);
            let queued = match &prompt {
                Prompt::Text(text) => assistant.prompt(text),
                Prompt::Explain { exchange, .. } => assistant.explain(*exchange).await,
                Prompt::Summarize {
                    authority, path, ..
                } => assistant.summarize(authority, path).await,
                Prompt::Rewrite {
                    body, instruction, ..
                } => assistant.rewrite(body, instruction),
            };
            let preview = queued.and_then(|_| assistant.preview());
            (assistant, preview)
        });
        self.await_assistant(
            job,
            cx,
            move |this, (assistant, preview), cx| match preview {
                Ok(body) if first || review => {
                    this.assistant.revision += 1;
                    this.assistant.live = Some(assistant);
                    this.assistant.phase = Phase::Review(OutboundPreview::new(&settings, body));
                    cx.notify();
                }
                Ok(_) => this.assistant_step(assistant, cx),
                Err(err) => this.assistant_fail(err, cx),
            },
        );
    }

    /// Keep a single cancellable worker per chat and discard late results
    /// after a project switch.
    fn await_assistant<T: Send + 'static>(
        &mut self,
        job: tokio::task::JoinHandle<T>,
        cx: &mut Context<Self>,
        finish: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let epoch = self.assistant.epoch;
        self.assistant.worker = Some(job.abort_handle());
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                if this.assistant.epoch != epoch {
                    return;
                }
                this.assistant.worker = None;
                match result {
                    Ok(value) => finish(this, value, cx),
                    Err(_) => {
                        this.assistant_fail("Assistant worker stopped unexpectedly.".into(), cx)
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Sends the reviewed request.
    pub fn assistant_confirm(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.assistant.phase, Phase::Review(_)) {
            return;
        }
        if let Some(assistant) = self.assistant.live.take() {
            self.assistant_step(assistant, cx);
        }
    }

    /// Drops the reviewed request; nothing was sent.
    pub fn assistant_cancel_review(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.assistant.phase, Phase::Review(_)) {
            return;
        }
        self.assistant.live = None;
        self.assistant.phase = Phase::Idle;
        let prompt = self.assistant.last_prompt.take();
        let a = &mut self.assistant;
        let remove = a.conversation_mut().is_some_and(|conv| {
            if matches!(conv.transcript.last(), Some(Entry::User { .. })) {
                conv.transcript.pop();
            }
            conv.messages.is_empty() && conv.transcript.is_empty()
        });
        if remove && let Some(id) = a.active.take() {
            a.conversations.retain(|c| c.id != id);
        }
        if let Some(Prompt::Text(text)) = prompt {
            a.restore_draft = Some(text);
        }
        a.rollback = None;
        a.revision += 1;
        cx.notify();
    }

    /// Approves or declines the pending tool call, just this once.
    pub fn assistant_resolve(&mut self, allow: bool, cx: &mut Context<Self>) {
        let Phase::Approval(call) = self.assistant.phase.clone() else {
            return;
        };
        let Some(mut assistant) = self.assistant.live.take() else {
            return;
        };
        if let Some(conv) = self.assistant.conversation_mut() {
            for entry in conv.transcript.iter_mut().rev() {
                if let Entry::Tool { id, outcome, .. } = entry
                    && *id == call.id
                {
                    *outcome = if allow {
                        ToolOutcome::Approved
                    } else {
                        ToolOutcome::Denied
                    };
                    break;
                }
            }
        }
        self.assistant.phase = Phase::Waiting(if allow {
            format!("Running {}…", call.name)
        } else {
            "Telling the model the call was declined…".into()
        });
        self.assistant.revision += 1;
        cx.notify();
        let before = assistant.messages().len();
        let job = super::automation::runtime().spawn(async move {
            let result = assistant.resolve(&call, allow).await;
            (assistant, result)
        });
        self.await_assistant(job, cx, move |this, step, cx| {
            this.assistant_turn(step, before, cx)
        });
    }

    /// Runs one provider round of `assistant`.
    fn assistant_step(&mut self, mut assistant: Assistant, cx: &mut Context<Self>) {
        let model = self.settings.data.assistant.model.clone();
        self.assistant.phase = Phase::Waiting(format!("Waiting for {model}…"));
        cx.notify();
        let before = assistant.messages().len();
        let store = self.credential_store();
        let reference = key_reference(&self.settings.data.assistant);
        let job = super::automation::runtime().spawn(async move {
            // The key is read at call time and dropped right after.
            let result = match store.get(&reference) {
                Ok(key) => match std::str::from_utf8(&key) {
                    Ok(key) => assistant.step(key).await,
                    Err(_) => Err("the stored API key is not valid text".into()),
                },
                Err(err) => Err(format!("could not read the API key: {err}")),
            };
            (assistant, result)
        });
        self.await_assistant(job, cx, move |this, step, cx| {
            this.assistant_turn(step, before, cx)
        });
    }

    /// Records a step's messages and continues, asks or finishes.
    fn assistant_turn(
        &mut self,
        (assistant, result): StepResult,
        before: usize,
        cx: &mut Context<Self>,
    ) {
        let turn = match result {
            Ok(turn) => turn,
            Err(err) => return self.assistant_fail(err, cx),
        };
        let policy = policy(&self.settings.data.assistant.permissions);
        let messages = assistant.messages().to_vec();
        let new = messages.get(before..).unwrap_or_default();
        let mut entries = entries_for(new, &policy);
        let mut reveal = None;
        if let Some(conv) = self.assistant.conversation_mut() {
            let start = conv.transcript.len();
            conv.transcript.append(&mut entries);
            mark_failures(&mut conv.transcript, new);
            conv.updated_ms = now_ms();
            if matches!(turn, Turn::Complete(_)) {
                conv.messages = messages.clone();
                conv.provider = self.settings.data.assistant.provider;
                conv.endpoint = endpoint(&self.settings.data.assistant).unwrap().to_string();
                reveal = conv.transcript[start..]
                    .iter()
                    .rposition(|e| matches!(e, Entry::Assistant { .. }))
                    .map(|i| start + i);
            }
        }
        self.assistant.revision += 1;
        match turn {
            Turn::Ready => self.assistant_step(assistant, cx),
            Turn::Pending(call) => {
                self.assistant.live = Some(assistant);
                self.assistant.phase = Phase::Approval(call);
                cx.notify();
            }
            Turn::Complete(_) => {
                self.assistant.phase = Phase::Idle;
                self.assistant.live = None;
                self.assistant.rollback = None;
                self.save_conversation(cx);
                self.assistant.last_prompt = None;
                if let Some(entry) = reveal {
                    self.start_reveal(entry, cx);
                }
                cx.notify();
            }
        }
    }

    fn assistant_fail(&mut self, err: String, cx: &mut Context<Self>) {
        let rollback = self.assistant.rollback.take();
        self.assistant.live = None;
        self.assistant.phase = Phase::Idle;
        if let Some(conv) = self.assistant.conversation_mut() {
            if let Some(messages) = rollback {
                conv.messages = messages;
            }
            conv.transcript.push(Entry::Error {
                text: format!("The request failed: {err}"),
            });
        }
        self.assistant.revision += 1;
        self.save_conversation(cx);
        cx.notify();
    }

    /// Sends the failed prompt again.
    pub fn assistant_retry(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.assistant.last_prompt.clone() else {
            return;
        };
        if self.assistant.busy() {
            return;
        }
        if let Some(conv) = self.assistant.conversation_mut() {
            if matches!(conv.transcript.last(), Some(Entry::Error { .. })) {
                conv.transcript.pop();
            }
            if matches!(conv.transcript.last(), Some(Entry::User { .. })) {
                conv.transcript.pop();
            }
        }
        self.assistant_send(prompt, false, cx);
    }

    fn start_reveal(&mut self, entry: usize, cx: &mut Context<Self>) {
        let Some(Entry::Assistant { text }) = self.assistant.transcript().get(entry) else {
            return;
        };
        let len = text.len();
        let step = (len / 45).max(REVEAL_MIN_STEP);
        self.assistant.reveal = Some(Reveal { entry, shown: 0 });
        let epoch = self.assistant.epoch;
        self.assistant.reveal_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REVEAL_FRAME).await;
                let done = this
                    .update(cx, |this, cx| {
                        let a = &mut this.assistant;
                        let Some(r) = a.reveal.as_mut().filter(|_| a.epoch == epoch) else {
                            return true;
                        };
                        r.shown += step;
                        a.revision += 1;
                        let done = r.shown >= len;
                        if done {
                            a.reveal = None;
                        }
                        cx.notify();
                        done
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        }));
    }

    /// Shows the whole reply at once.
    pub fn assistant_finish_reveal(&mut self, cx: &mut Context<Self>) {
        self.assistant.reveal = None;
        self.assistant.reveal_task = None;
        cx.notify();
    }
}

/// The context label of a sent exchange.
pub(crate) fn context_label(item: &SentItem) -> String {
    format!(
        "{} {} · #{}",
        item.method,
        item.url,
        item.exchange_id.as_i64()
    )
}

/// Authority (`host:port`, as history stores it) and path of a sent URL.
pub(crate) fn endpoint_of(item: &SentItem) -> Option<(String, String)> {
    let url = url::Url::parse(&item.url).ok()?;
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    Some((format!("{host}:{port}"), url.path().to_string()))
}

/// The body of a raw HTTP message.
pub(crate) fn body_of(raw: &str) -> &str {
    raw.split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .map_or("", |(_, body)| body)
}

#[cfg(test)]
mod tests {
    use super::{
        AssistantSettings, Entry, Permission, ProviderKind, ToolOutcome, endpoint, entries_for,
        mark_failures, policy,
    };
    use serde_json::json;

    #[test]
    fn endpoints_append_paths_and_refuse_plain_http() {
        let mut s = AssistantSettings::default();
        assert_eq!(
            endpoint(&s).unwrap().as_str(),
            "https://api.anthropic.com/v1/messages"
        );
        s.provider = ProviderKind::OpenAi;
        s.base_url = "http://127.0.0.1:9000/v1/".into();
        assert_eq!(
            endpoint(&s).unwrap().as_str(),
            "http://127.0.0.1:9000/v1/chat/completions"
        );
        s.base_url = "http://example.test/v1".into();
        assert!(endpoint(&s).is_err());
        s.base_url = "https://llm.example.test/v1/chat/completions".into();
        assert_eq!(
            endpoint(&s).unwrap().as_str(),
            "https://llm.example.test/v1/chat/completions"
        );
    }

    #[test]
    fn transcript_lists_text_then_tool_calls() {
        let policy = policy(&Default::default());
        let messages = vec![json!({"role":"assistant","content":[
            {"type":"text","text":"Let me look."},
            {"type":"tool_use","id":"t1","name":"list_exchanges","input":{"limit":5}},
            {"type":"tool_use","id":"t2","name":"send_request","input":{"target":"http://a"}}
        ]})];
        let entries = entries_for(&messages, &policy);
        assert!(matches!(&entries[0], Entry::Assistant { text } if text == "Let me look."));
        assert!(matches!(
            &entries[1],
            Entry::Tool {
                outcome: ToolOutcome::Ran,
                ..
            }
        ));
        assert!(matches!(
            &entries[2],
            Entry::Tool {
                outcome: ToolOutcome::Pending,
                ..
            }
        ));
        let mut transcript = entries;
        mark_failures(
            &mut transcript,
            &[
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true}]}),
            ],
        );
        assert!(matches!(
            &transcript[1],
            Entry::Tool {
                outcome: ToolOutcome::Failed,
                ..
            }
        ));
    }

    #[test]
    fn policies_ignore_unknown_tools() {
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("list_exchanges".to_string(), Permission::Ask);
        overrides.insert("nope".to_string(), Permission::Allow);
        let p = policy(&overrides);
        assert_eq!(p.permission("list_exchanges"), Permission::Ask);
        assert_eq!(p.permission("send_request"), Permission::Ask);
    }
}
