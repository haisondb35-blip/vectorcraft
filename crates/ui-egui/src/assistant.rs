//! The Claude pane (Window > Claude): ask Claude, or ChatGPT through OpenAI's Codex CLI, to work on
//! the open artwork, as Copilot does in Office.
//!
//! The pane runs Claude Code (`claude`, installed and signed in on this computer) in print mode
//! with one MCP server, `vectorcraft-cli mcp --connect`, attached to this window through a control
//! channel of its own: a loopback port chosen by the system and a random token per run, so only
//! the Claude this pane starts can drive the app. Claude sees and changes the artwork the
//! person sees, with the same commands as the menus (each one undoable), and nothing else: the
//! MCP configuration is strict, Claude Code's own file, shell and web tools are refused, and it
//! runs in an empty folder of its own.
//!
//! Replies stream in as Claude Code's `stream-json` lines ([`parse_line`]); the conversation
//! continues across questions (`--resume`) until New chat.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub mod api;
pub mod embed;
mod memory;
pub use memory::{Memory, Store};

use craft::automation::ControlRequest;

/// Starts a control channel for the pane: given the token requests must carry, the port it
/// listens on (127.0.0.1) and the requests it receives. The desktop app provides it.
pub type ControlStarter = Box<dyn Fn(&egui::Context, &str) -> Option<(u16, Receiver<ControlRequest>)>>;

/// What starts Claude for a question (the real one runs `claude`; tests use a fake).
pub type Launcher = Arc<dyn Fn(Launch) -> Result<Running, String> + Send + Sync>;

/// One question for Claude.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub prompt: String,
    /// The conversation to continue.
    pub session: Option<String>,
    /// The MCP configuration file (the VectorCraft server, connected to this window).
    pub mcp_config: PathBuf,
    /// The folder Claude runs in.
    pub work_dir: PathBuf,
    /// Who answers.
    pub provider: Provider,
    /// The MCP server the configuration file names (Codex takes it on its command line).
    pub server: McpServer,
    /// Address, model and key, for an assistant reached over HTTP ([`Provider::is_api`]).
    pub api: Option<api::Config>,
    /// The Claude model that answers (Claude Code's `--model`).
    pub model: ClaudeModel,
}

/// Which Claude model answers in the pane. Sonnet by default: it does the app's work well for a
/// fraction of Opus's use of the plan's limits; Opus for hard jobs, Haiku for quick ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClaudeModel {
    #[default]
    Sonnet,
    Opus,
    Haiku,
}

impl ClaudeModel {
    pub const ALL: [ClaudeModel; 3] = [ClaudeModel::Sonnet, ClaudeModel::Opus, ClaudeModel::Haiku];

    /// Claude Code's alias for it.
    pub fn key(self) -> &'static str {
        match self {
            ClaudeModel::Sonnet => "sonnet",
            ClaudeModel::Opus => "opus",
            ClaudeModel::Haiku => "haiku",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ClaudeModel::Sonnet => "Sonnet",
            ClaudeModel::Opus => "Opus",
            ClaudeModel::Haiku => "Haiku",
        }
    }

    pub fn from_key(key: &str) -> Option<ClaudeModel> {
        ClaudeModel::ALL.into_iter().find(|m| m.key() == key)
    }

    /// How hard it thinks (Claude Code's `effortLevel`), whatever the user's own Claude Code
    /// settings say: low, but medium for Opus, chosen for hard jobs.
    pub fn effort(self) -> &'static str {
        if self == ClaudeModel::Opus { "medium" } else { "low" }
    }
}

/// Past this many tokens of conversation (what one step reads again), the next question starts
/// a fresh conversation with a recap instead: every tool call re-reads the whole conversation, and
/// a long one (slide images pile up in it) spends the plan's limits many times faster.
pub const CONTEXT_LIMIT: u64 = 120_000;

/// Which assistant answers in the pane: Claude Code, or ChatGPT through OpenAI's Codex CLI. Both
/// are programs installed and signed in on this computer, and both get only this app's tools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Provider {
    #[default]
    Claude,
    Codex,
    /// Models running on this computer (Ollama): nothing leaves it.
    Ollama,
    /// Any OpenAI-compatible API (OpenAI, OpenRouter, LM Studio…) with the person's own key.
    OpenAi,
    /// Google's Gemini with the person's own key.
    Gemini,
}

impl Provider {
    pub const ALL: [Provider; 5] = [Provider::Claude, Provider::Codex, Provider::Ollama, Provider::OpenAi, Provider::Gemini];

    /// What the pane calls it in a sentence ("Ask Claude…").
    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "ChatGPT",
            Provider::Ollama => "Ollama",
            Provider::OpenAi => "the model",
            Provider::Gemini => "Gemini",
        }
    }

    /// Reached over HTTP by the pane itself ([`api`]): no program to install or sign in to.
    pub fn is_api(self) -> bool {
        matches!(self, Provider::Ollama | Provider::OpenAi | Provider::Gemini)
    }

    pub fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "ChatGPT (Codex)",
            Provider::Ollama => "Ollama (this computer)",
            Provider::OpenAi => "OpenAI-compatible (your key)",
            Provider::Gemini => "Gemini (your key)",
        }
    }

    /// The name it is saved under.
    pub fn key(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Ollama => "ollama",
            Provider::OpenAi => "openai",
            Provider::Gemini => "gemini",
        }
    }

    pub fn from_key(key: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.key() == key)
    }

    /// The program, if it is installed.
    pub fn find(self) -> Option<PathBuf> {
        match self {
            Provider::Claude => find_claude(),
            Provider::Codex => find_codex(),
            Provider::Ollama | Provider::OpenAi | Provider::Gemini => None,
        }
    }

    /// The program's own sign-in command (it opens a browser).
    fn sign_in_args(self) -> &'static [&'static str] {
        match self {
            Provider::Claude => &["auth", "login"],
            Provider::Codex => &["login"],
            Provider::Ollama | Provider::OpenAi | Provider::Gemini => &[],
        }
    }

    /// Its download page, for when it can't be installed from the pane.
    fn download_page(self) -> &'static str {
        match self {
            Provider::Claude => "https://claude.com/claude-code",
            Provider::Codex => "https://developers.openai.com/codex/cli",
            Provider::Ollama => "https://ollama.com/download",
            Provider::OpenAi => "https://platform.openai.com/api-keys",
            Provider::Gemini => "https://aistudio.google.com/apikey",
        }
    }

    /// The PowerShell that installs it with its maker's own installer: Anthropic's for Claude
    /// Code, npm's package for Codex (when Node.js is there). `None`: open the download page.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn install_script(self) -> Option<&'static str> {
        match self {
            Provider::Claude => Some("irm https://claude.ai/install.ps1 | iex"),
            Provider::Codex => find_in(&["npm.cmd", "npm.exe", "npm"]).map(|_| "npm install -g @openai/codex"),
            Provider::Ollama | Provider::OpenAi | Provider::Gemini => None,
        }
    }

    /// Where to get it.
    fn install_hint(self) -> &'static str {
        match self {
            Provider::Claude => "Claude Code isn't installed: install it from https://claude.com/claude-code, then sign in",
            Provider::Codex => "Codex isn't installed: install OpenAI's Codex CLI (https://developers.openai.com/codex), then sign in with ChatGPT",
            Provider::Ollama => "Ollama isn't running: install it from https://ollama.com, then get a model that can use tools (ollama pull qwen3)",
            Provider::OpenAi => "Add your API key in Settings (or another OpenAI-compatible server's address and key)",
            Provider::Gemini => "Add your Gemini API key in Settings (https://aistudio.google.com/apikey)",
        }
    }
}

/// An MCP server: the program, its arguments and the environment it needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpServer {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Whether the chosen assistant is installed and signed in.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Login {
    /// Not looked at yet.
    #[default]
    Unchecked,
    Checking,
    /// Signed in, as this account (or how).
    SignedIn(String),
    SignedOut,
    /// Not installed.
    Missing,
    /// It couldn't tell (the program failed): what it said.
    Unknown(String),
}

/// A question being answered: its events, and how to stop it.
pub struct Running {
    pub events: Receiver<Event>,
    pub stop: Box<dyn FnOnce() + Send>,
}

/// What Claude Code reports while it answers.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The conversation's id (to continue it).
    Session(String),
    /// What Claude says while it works ("Let me look at the slide…").
    Text(String),
    /// A tool it is using, in words ("Added a slide", "Ran slide.new").
    Step(String),
    /// The reply, once it has finished.
    Answer(String),
    /// Finished, with the error if it failed.
    Done(Option<String>),
    /// How many tokens of conversation the assistant read for its last step.
    Context(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    /// The reply (Markdown).
    Claude,
    /// What Claude did on the way, one line each, folded under the reply.
    Work,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub role: Role,
    pub text: String,
}

/// The longest conversation kept on screen.
const MAX_MESSAGES: usize = 400;
/// The longest line read from Claude Code (a slide image in a tool result can be large).
const MAX_LINE: u64 = 16 << 20;

/// Appended to Claude Code's system prompt.
pub const SYSTEM_PROMPT: &str = "You are the assistant inside VectorCraft, a professional vector illustration app, shown in a narrow side pane. \
The artwork the user has open is in the running app: work on it only through the vectorcraft tools, which act on exactly what the user sees \
(every change can be undone with Ctrl+Z). Look before you change: inspect the document and its objects, and check the result before you finish. \
Prefer the app's commands over pointer input. \
Read text before images: render or take a screenshot only when the look matters, at a small scale, and not twice without a change in between. Reply in the language the user writes in. Work silently: don't narrate your steps. Your final reply is read in the narrow pane, so keep it short: \
one or two plain sentences, then at most five short bullet points saying what you changed or found. No headings, tables or code unless asked. Other Craft apps open on this computer (GridCraft, WordCraft, DeckCraft, PdfCraft, PhotoCraft, VectorCraft, FilmCraft, CadCraft, FigCraft, LightCraft, EffectCraft) may be connected too, as tools named after the app: \
use them when the user asks for another app's data (for example, read the drawing open in CadCraft to build from it), and don't change another app's document unless asked.";

/// Claude Code's own tools the pane refuses: Claude works on the artwork, not the computer.
pub const REFUSED_TOOLS: &[&str] =
    &["Bash", "BashOutput", "KillShell", "Edit", "MultiEdit", "Write", "NotebookEdit", "Read", "Glob", "Grep", "LS", "WebFetch", "WebSearch", "Task"];

pub struct Assistant {
    pub messages: Vec<Msg>,
    /// Where each file\'s conversation is remembered (the desktop app sets it; none in tests).
    pub memory: Option<Store>,
    /// The conversations a save writes into their files (Save chat with file).
    pub shelf: Arc<Mutex<memory::Shelf>>,
    /// Reads the conversation saved in a file (the apps whose files can hold one).
    pub embedded_reader: Option<fn(&str) -> Option<Value>>,
    /// The document the conversation is about: its identity in this run, and its file.
    doc: Option<(u64, Option<String>)>,
    /// Conversations about documents not saved yet, by identity, while this window runs.
    untitled: std::collections::HashMap<u64, Memory>,
    /// The question with a recap, asked again without the conversation id if continuing fails.
    retry: Option<String>,
    /// Whether the answer in progress has said or done anything.
    answered: bool,
    pub input: String,
    /// The message box, once drawn: while it has the keyboard, the window's shortcuts leave its keys alone.
    input_id: Option<egui::Id>,
    /// The conversation being continued.
    pub session: Option<String>,
    running: Option<Running>,
    /// What Claude last said on the way, shown as the reply if it finishes without one.
    last_note: Option<String>,
    /// The pane's control channel: requests from the Claude it started.
    pub control_rx: Option<Receiver<ControlRequest>>,
    port: Option<u16>,
    token: String,
    pub starter: Option<ControlStarter>,
    pub launcher: Launcher,
    /// `vectorcraft-cli` (default: beside the running executable).
    pub cli: Option<PathBuf>,
    work_dir: Option<PathBuf>,
    /// Who answers.
    pub provider: Provider,
    /// Whether that assistant is installed and signed in.
    pub login: Login,
    login_rx: Option<Receiver<Login>>,
    /// Address, model and key of the assistant reached over HTTP that answers, if one does.
    pub api: api::Config,
    /// Its settings are open above the conversation.
    pub api_open: bool,
    /// The assistant last chosen was read from the shared settings.
    provider_read: bool,
    /// The Claude model that answers.
    pub model: ClaudeModel,
    /// Tokens of conversation the assistant read for its last step ([`CONTEXT_LIMIT`]).
    pub context: u64,
}

impl Default for Assistant {
    fn default() -> Self {
        Assistant {
            messages: Vec::new(),
            memory: None,
            shelf: Arc::default(),
            embedded_reader: None,
            doc: None,
            untitled: std::collections::HashMap::new(),
            retry: None,
            answered: false,
            input: String::new(),
            input_id: None,
            session: None,
            running: None,
            last_note: None,
            control_rx: None,
            port: None,
            token: String::new(),
            starter: None,
            launcher: Arc::new(launch),
            cli: None,
            work_dir: None,
            provider: Provider::default(),
            login: Login::default(),
            login_rx: None,
            api: api::Config::default(),
            api_open: false,
            provider_read: false,
            model: ClaudeModel::default(),
            context: 0,
        }
    }
}

impl Drop for Assistant {
    fn drop(&mut self) {
        self.stop();
        if let Some(m) = &self.memory {
            m.leave();
        }
        // The remembered conversations\' folder stays; a temporary one goes.
        if self.memory.is_none()
            && let Some(d) = &self.work_dir
        {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// 256 random bits as 64 hex digits (the CLI refuses a shorter token), from the standard
/// library's randomly keyed hasher. Made when the
/// first question is sent, in the desktop app only (the web build has no clock to read and runs
/// no Claude Code).
#[allow(clippy::disallowed_methods)]
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let part = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(salt);
        h.write_u32(std::process::id());
        h.finish()
    };
    format!("{:016x}{:016x}{:016x}{:016x}", part(1), part(2), part(3), part(4))
}

impl Assistant {
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    fn push(&mut self, role: Role, text: impl Into<String>) {
        self.messages.push(Msg { role, text: text.into() });
        if self.messages.len() > MAX_MESSAGES {
            let extra = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(..extra);
        }
    }

    /// Start a new conversation.
    pub fn new_chat(&mut self) {
        self.stop();
        self.messages.clear();
        self.session = None;
        self.retry = None;
        self.context = 0;
        self.remember();
    }

    /// Stop the answer in progress.
    pub fn stop(&mut self) {
        if let Some(r) = self.running.take() {
            (r.stop)();
            self.push(Role::Error, "Stopped.");
        }
    }

    /// The folder Claude runs in and the MCP configuration that connects it to this window,
    /// starting the pane's control channel the first time.
    fn prepare(&mut self, ctx: &egui::Context) -> Result<(PathBuf, PathBuf, McpServer), String> {
        if self.port.is_none() {
            if self.token.is_empty() {
                self.token = random_token();
            }
            let starter = self.starter.as_ref().ok_or("the Claude pane needs the VectorCraft desktop app")?;
            let (port, rx) = starter(ctx, &self.token).ok_or("couldn't open a control channel for Claude")?;
            self.port = Some(port);
            self.control_rx = Some(rx);
        }
        let port = self.port.ok_or("no control channel")?;
        let dir = match &self.work_dir {
            Some(d) => d.clone(),
            None => {
                let d = self
                    .memory
                    .as_ref()
                    .map_or_else(|| std::env::temp_dir().join(format!("vectorcraft-claude-{}", std::process::id())), Store::work_dir);
                std::fs::create_dir_all(&d).map_err(|e| format!("couldn't create {}: {e}", d.display()))?;
                self.work_dir = Some(d.clone());
                d
            }
        };
        let cli = self.cli.clone().or_else(cli_path).ok_or("vectorcraft-cli wasn't found next to VectorCraft; reinstall VectorCraft")?;
        let mut config = mcp_config(&cli, port, &self.token);
        self.join_peers(&mut config);
        let path = dir.join("mcp.json");
        std::fs::write(&path, config.to_string()).map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
        Ok((dir, path, mcp_server(&cli, port, &self.token)))
    }

    /// Ask Claude what's in the input box.
    pub fn send(&mut self, ctx: &egui::Context) {
        let prompt = self.input.trim().to_string();
        if prompt.is_empty() || self.busy() {
            return;
        }
        self.input.clear();
        self.last_note = None;
        // A long conversation goes on in a fresh one, with the recap below.
        let fresh = self.session.is_some() && self.context > CONTEXT_LIMIT;
        if fresh {
            self.session = None;
        }
        self.context = 0;
        // Earlier messages without a conversation to continue (another computer, another
        // assistant, or it is gone): they travel with the question.
        let recap = memory::recap(&self.messages).map(|r| memory::with_recap(&r, &prompt));
        self.retry = if self.session.is_some() { recap.clone() } else { None };
        let asked = if self.session.is_none() { recap.unwrap_or_else(|| prompt.clone()) } else { prompt.clone() };
        self.answered = false;
        self.push(Role::User, prompt.clone());
        if fresh {
            self.work("Long conversation: continued in a fresh one with a recap, to save usage".to_string());
        }
        let model = self.model;
        let launched = self.prepare(ctx).and_then(|(work_dir, mcp_config, server)| {
            (self.launcher)(Launch {
                prompt: asked,
                session: self.session.clone(),
                mcp_config,
                work_dir,
                provider: self.provider,
                server,
                api: self.api_config(),
                model,
            })
        });
        match launched {
            Ok(r) => self.running = Some(r),
            Err(e) => self.push(Role::Error, e),
        }
    }

    /// Answer with `provider` from now on: a new conversation (one assistant can't continue the
    /// other's), and its sign-in is checked.
    pub fn set_provider(&mut self, provider: Provider) {
        if provider == self.provider {
            return;
        }
        // A new conversation (one assistant can't continue the other's); the messages stay and
        // go to the new one as a recap.
        self.stop();
        self.session = None;
        self.provider = provider;
        self.load_api();
        self.remember();
        self.login = Login::Unchecked;
        self.check_login();
    }

    /// The HTTP assistant's settings for the chosen provider, as saved (or its defaults).
    pub fn load_api(&mut self) {
        self.api = api::load(self.memory.as_ref().map(Store::dir), self.provider);
        self.api_open = false;
    }

    /// Keep the HTTP assistant's settings (on this computer only) and check it again.
    pub fn save_api(&mut self) -> Result<(), String> {
        let saved = match &self.memory {
            Some(store) => api::save(store.dir(), self.provider, &self.api),
            None => Ok(()),
        };
        self.check_login();
        saved
    }

    fn api_config(&self) -> Option<api::Config> {
        self.provider.is_api().then(|| self.api.clone())
    }

    /// Look, in the background, at whether the assistant is installed and signed in.
    pub fn check_login(&mut self) {
        let (tx, rx) = channel();
        let provider = self.provider;
        let cfg = self.api.clone();
        self.login = Login::Checking;
        self.login_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(login_status(provider, &cfg));
        });
    }

    /// Take in a finished sign-in check.
    pub fn poll_login(&mut self) {
        if let Some(rx) = &self.login_rx {
            match rx.try_recv() {
                Ok(l) => {
                    self.login = l;
                    self.login_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.login_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    /// Open the assistant's own sign-in in a console window (it opens the browser); the check
    /// runs again when the pane is next used.
    pub fn sign_in(&mut self) -> Result<(), String> {
        let exe = self.provider.find().ok_or(self.provider.install_hint())?;
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(["/c", "start", "Sign in", "cmd", "/k"]).arg(&exe).args(self.provider.sign_in_args());
            cmd.spawn().map_err(|e| format!("couldn't open the sign-in window: {e}"))?;
        }
        #[cfg(not(windows))]
        {
            let _ = exe;
            return Err(format!("run `{} {}` in a terminal to sign in", self.provider.key(), self.provider.sign_in_args().join(" ")));
        }
        #[allow(unreachable_code)]
        {
            self.login = Login::Unchecked;
            Ok(())
        }
    }

    /// Install the assistant with its maker's installer, in a console window the person watches;
    /// the sign-in is checked again once that window is closed. Without a way to install it
    /// from here, its download page opens instead.
    pub fn install(&mut self) -> Result<(), String> {
        #[cfg(windows)]
        {
            let Some(script) = self.provider.install_script() else {
                std::process::Command::new("cmd")
                    .args(["/c", "start", "", self.provider.download_page()])
                    .spawn()
                    .map_err(|e| format!("couldn't open {}: {e}", self.provider.download_page()))?;
                return Ok(());
            };
            let command = format!("{script}; Write-Host; Read-Host 'Done. Press Enter to close this window'");
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "start", "Install", "/wait", "powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &command])
                .spawn()
                .map_err(|e| format!("couldn't open the install window: {e}"))?;
            let (tx, rx) = channel();
            let provider = self.provider;
            let cfg = self.api.clone();
            self.login = Login::Checking;
            self.login_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = child.wait();
                let _ = tx.send(login_status(provider, &cfg));
            });
            Ok(())
        }
        #[cfg(not(windows))]
        Err(format!("install it from {}", self.provider.download_page()))
    }

    /// Add a line to this answer's work (one folded entry under the question).
    fn work(&mut self, line: String) {
        match self.messages.last_mut() {
            Some(m) if m.role == Role::Work => {
                m.text.push('\n');
                m.text.push_str(&line);
            }
            _ => self.push(Role::Work, line),
        }
    }

    /// Take in what Claude has reported since the last frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(run) = &self.running else { return };
        let mut retry = None;
        let mut events = Vec::new();
        let mut gone = false;
        loop {
            match run.events.try_recv() {
                Ok(e) => events.push(e),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    gone = true;
                    break;
                }
            }
        }
        let mut done = gone;
        for e in events {
            match e {
                Event::Session(id) => self.session = Some(id),
                Event::Context(n) => self.context = n,
                Event::Text(t) => {
                    self.answered = true;
                    let first = t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
                    let short: String = first.chars().take(140).collect();
                    self.work(format!("“{short}”"));
                    self.last_note = Some(t);
                }
                Event::Step(s) => {
                    self.answered = true;
                    self.work(s);
                }
                Event::Answer(a) => {
                    self.answered = true;
                    self.last_note = None;
                    self.push(Role::Claude, a);
                }
                Event::Done(err) => {
                    match err {
                        // The remembered conversation couldn't be continued: ask again,
                        // once, with the recap.
                        Some(_) if !self.answered && self.retry.is_some() => {
                            retry = self.retry.take();
                        }
                        Some(e) => self.push(Role::Error, e),
                        // Finished without a reply of its own: what it said last is the reply.
                        None => {
                            if let Some(n) = self.last_note.take() {
                                self.push(Role::Claude, n);
                            }
                        }
                    }
                    done = true;
                }
            }
        }
        if done {
            self.running = None;
            self.retry = None;
            if let Some(prompt) = retry {
                self.session = None;
                self.relaunch(ctx, prompt);
            }
            self.remember();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }

    /// Ask again (the question is already on screen).
    fn relaunch(&mut self, ctx: &egui::Context, prompt: String) {
        self.answered = false;
        let launched = self.prepare(ctx).and_then(|(work_dir, mcp_config, server)| {
            (self.launcher)(Launch {
                prompt,
                session: None,
                mcp_config,
                work_dir,
                provider: self.provider,
                server,
                api: self.api_config(),
                model: self.model,
            })
        });
        match launched {
            Ok(r) => self.running = Some(r),
            Err(e) => self.push(Role::Error, e),
        }
    }

    fn current(&self) -> Memory {
        Memory { messages: self.messages.clone(), provider: Some(self.provider.key().to_string()), session: self.session.clone() }
    }

    /// Keep the conversation for the document it is about.
    fn remember(&mut self) {
        self.shelve();
        let m = self.current();
        match &self.doc {
            Some((_, Some(path))) => {
                if let Some(store) = &self.memory {
                    store.save(path, &m);
                }
            }
            Some((id, None)) => {
                self.untitled.insert(*id, m);
            }
            None => {}
        }
    }

    /// The conversation for the document on screen: `id` tells documents apart in this run,
    /// `path` is its file (none until it is saved). A document saved under a new name keeps its
    /// conversation; another document brings back its own (remembered on this computer, or
    /// `embedded` in its file), or starts empty. Not while an answer is coming.
    pub fn follow_document(&mut self, id: u64, path: Option<&str>, embedded: Option<&Value>) {
        if self.busy() || self.doc.as_ref().is_some_and(|(i, p)| *i == id && p.as_deref() == path) {
            return;
        }
        let same = self.doc.as_ref().is_some_and(|(i, _)| *i == id);
        if !same {
            self.remember();
        }
        let restored = if same {
            None
        } else if let Some(p) = path {
            let mut m = self.memory.as_ref().map(|s| s.load(p)).unwrap_or_default();
            if m.is_empty()
                && let Some(v) = embedded.cloned().or_else(|| self.embedded_reader.and_then(|read| read(p)))
            {
                m = Memory::from_json(&v);
            }
            Some(m)
        } else {
            Some(self.untitled.remove(&id).unwrap_or_default())
        };
        if same && let Some((_, None)) = &self.doc {
            self.untitled.remove(&id);
        }
        self.doc = Some((id, path.map(str::to_string)));
        if let Some(m) = restored {
            self.messages = m.messages;
            self.input.clear();
            self.retry = None;
            // An id from another assistant (or none) can't continue it here: the recap will.
            self.session = m.session.filter(|_| m.provider.as_deref() == Some(self.provider.key()));
        }
        self.remember();
    }

    /// The conversation as a file embeds it (without this computer's conversation id).
    pub fn portable(&self) -> Option<Value> {
        (!self.messages.is_empty()).then(|| self.current().to_json(true))
    }
}

/// `vectorcraft-cli` beside the running executable.
fn cli_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) { "vectorcraft-cli.exe" } else { "vectorcraft-cli" };
    let p = exe.parent()?.join(name);
    p.is_file().then_some(p)
}

/// The MCP configuration: the VectorCraft server, connected to this window with its token.
pub fn mcp_config(cli: &Path, port: u16, token: &str) -> Value {
    json!({
        "mcpServers": {
            "vectorcraft": {
                "type": "stdio",
                "command": cli.to_string_lossy(),
                "args": ["mcp", "--connect", format!("127.0.0.1:{port}")],
                "env": { "VECTORCRAFT_CONTROL_TOKEN": token },
            }
        }
    })
}

/// The vectorcraft server connected to this window with its token, as Codex takes it.
pub fn mcp_server(cli: &Path, port: u16, token: &str) -> McpServer {
    McpServer {
        command: cli.to_path_buf(),
        args: vec!["mcp".into(), "--connect".into(), format!("127.0.0.1:{port}")],
        env: vec![("VECTORCRAFT_CONTROL_TOKEN".into(), token.into())],
    }
}

/// What Codex is told before the first question (it has no separate system prompt).
pub fn codex_instructions() -> String {
    format!(
        "{SYSTEM_PROMPT} Use only the vectorcraft tools (and, when the user asks for their data, the other Craft apps\' tools): don't run shell commands or read or write files on the computer."
    )
}

/// A TOML basic string, for Codex's `-c key=value` settings.
fn toml_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Codex's command-line arguments for a question (the prompt goes in on stdin, `-`): JSON
/// events, a read-only sandbox that never asks for approval, and the vectorcraft server.
pub fn codex_args(l: &Launch) -> Vec<String> {
    let mut a: Vec<String> = ["exec", "--json", "--skip-git-repo-check", "--sandbox", "read-only", "-c", "approval_policy=\"never\""]
        .into_iter()
        .map(String::from)
        .collect();
    // Codex's own settings can turn on plugins (Computer Use, a browser…) that try to drive this
    // window through the screen instead of the app's tools, and are refused here: leave them out.
    // Sign-in still comes from Codex's folder.
    a.insert(3, "--ignore-user-config".into());
    // Thinks less per step: the pane's jobs are many small tool calls, and effort spends the plan.
    a.push("-c".into());
    a.push("model_reasoning_effort=\"low\"".into());
    let server = &l.server;
    a.push("-c".into());
    a.push(format!("mcp_servers.vectorcraft.command={}", toml_str(&server.command.to_string_lossy())));
    a.push("-c".into());
    a.push(format!("mcp_servers.vectorcraft.args=[{}]", server.args.iter().map(|x| toml_str(x)).collect::<Vec<_>>().join(",")));
    // Codex asks before a tool that may change something; with approval_policy "never" no one can
    // answer and the call is refused. The app's own tools are approved (every change is undoable).
    a.push("-c".into());
    a.push("mcp_servers.vectorcraft.default_tools_approval_mode=\"approve\"".into());
    if !server.env.is_empty() {
        a.push("-c".into());
        a.push(format!(
            "mcp_servers.vectorcraft.env={{{}}}",
            server.env.iter().map(|(k, v)| format!("{k}={}", toml_str(v))).collect::<Vec<_>>().join(",")
        ));
    }
    a.extend(memory::codex_peer_args(&l.mcp_config, "vectorcraft"));
    if let Some(s) = &l.session {
        a.push("resume".into());
        a.push(s.clone());
    }
    a.push("-".into());
    a
}

/// Where Codex is: `CODEX_PATH`, `codex` on the PATH, else where its Windows installer puts it.
pub fn find_codex() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CODEX_PATH").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    find_in(if cfg!(windows) { &["codex.exe", "codex.cmd"] } else { &["codex"] })
}

/// The events in one line of `codex exec --json` (none for lines the pane doesn't show).
pub fn parse_codex_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let item = v.get("item").unwrap_or(&Value::Null);
    match (v.get("type").and_then(Value::as_str), item.get("type").and_then(Value::as_str)) {
        (Some("thread.started"), _) => s(&v, "thread_id").map(Event::Session).into_iter().collect(),
        // What it says; the last of a turn is the reply (taken when the turn completes).
        (Some("item.completed"), Some("agent_message")) => {
            s(item, "text").map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).map(Event::Text).into_iter().collect()
        }
        (Some("item.started"), Some("mcp_tool_call")) => {
            s(item, "tool").map(|t| Event::Step(describe(&t, item.get("arguments").unwrap_or(&Value::Null)))).into_iter().collect()
        }
        (Some("item.started"), Some("command_execution")) => vec![Event::Step("Ran a command".into())],
        (Some("turn.completed"), _) => {
            let read = v.pointer("/usage/input_tokens").and_then(Value::as_u64);
            read.map(Event::Context).into_iter().chain([Event::Done(None)]).collect()
        }
        (Some("turn.failed"), _) => {
            vec![Event::Done(Some(v.pointer("/error/message").and_then(Value::as_str).unwrap_or("ChatGPT couldn't finish").to_string()))]
        }
        (Some("error"), _) => vec![Event::Done(Some(s(&v, "message").unwrap_or_else(|| "ChatGPT couldn't finish".into())))],
        _ => Vec::new(),
    }
}

/// `claude auth status --json`'s answer.
pub fn parse_claude_status(stdout: &str) -> Login {
    let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) else { return Login::Unknown(stdout.trim().chars().take(200).collect()) };
    if v.get("loggedIn").and_then(Value::as_bool) == Some(true) {
        let who = v.get("email").or_else(|| v.get("authMethod")).and_then(Value::as_str).unwrap_or("signed in");
        Login::SignedIn(who.to_string())
    } else {
        Login::SignedOut
    }
}

/// `codex login status`'s answer ("Logged in using ChatGPT", "Not logged in").
pub fn parse_codex_status(output: &str) -> Login {
    let text = output.trim();
    if let Some(line) = text.lines().find(|l| l.trim_start().starts_with("Logged in")) {
        let how = line.trim().trim_start_matches("Logged in").trim().trim_start_matches("using").trim();
        Login::SignedIn(if how.is_empty() { "signed in".to_string() } else { how.to_string() })
    } else if text.to_ascii_lowercase().contains("not logged in") {
        Login::SignedOut
    } else {
        Login::Unknown(text.chars().take(200).collect())
    }
}

/// Run the assistant's own status command (no window, no browser).
fn login_status(provider: Provider, cfg: &api::Config) -> Login {
    if provider.is_api() {
        #[cfg(not(target_arch = "wasm32"))]
        return api::status(provider, cfg);
        #[cfg(target_arch = "wasm32")]
        return Login::Missing;
    }
    let _ = cfg;
    let Some(exe) = provider.find() else { return Login::Missing };
    let mut cmd = std::process::Command::new(&exe);
    match provider {
        Provider::Claude => cmd.args(["auth", "status", "--json"]),
        Provider::Codex | Provider::Ollama | Provider::OpenAi | Provider::Gemini => cmd.args(["login", "status"]),
    };
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) => {
            let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            match provider {
                Provider::Claude => parse_claude_status(&String::from_utf8_lossy(&out.stdout)),
                Provider::Codex | Provider::Ollama | Provider::OpenAi | Provider::Gemini => parse_codex_status(&text),
            }
        }
        Err(e) => Login::Unknown(e.to_string()),
    }
}

/// Claude Code's command-line arguments for a question (the prompt goes in on stdin).
pub fn claude_args(l: &Launch) -> Vec<String> {
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--strict-mcp-config", "--allowedTools", "mcp__vectorcraft"]
        .into_iter()
        .map(String::from)
        .collect();
    memory::allow_peers(&mut a, &l.mcp_config);
    // The model and effort the pane chose, not the user's own Claude Code defaults.
    a.push("--model".into());
    a.push(l.model.key().into());
    a.push("--settings".into());
    a.push(json!({ "effortLevel": l.model.effort() }).to_string());
    a.push("--mcp-config".into());
    a.push(l.mcp_config.to_string_lossy().into_owned());
    a.push("--disallowedTools".into());
    a.extend(REFUSED_TOOLS.iter().map(|t| t.to_string()));
    a.push("--append-system-prompt".into());
    a.push(SYSTEM_PROMPT.into());
    if let Some(s) = &l.session {
        a.push("--resume".into());
        a.push(s.clone());
    }
    a
}

/// Where Claude Code is: `VECTORCRAFT_CLAUDE`, else `claude` on the PATH (on Windows the native
/// `claude.exe`, else npm's `claude.cmd`).
pub fn find_claude() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VECTORCRAFT_CLAUDE").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    find_in(if cfg!(windows) { &["claude.exe", "claude.cmd"] } else { &["claude"] })
}

/// The first of `names` on PATH, or in the folders the assistants' installers use (the app's
/// PATH dates from before an install made from the pane): Claude Code's `~/.local/bin`, npm's
/// global folder and Codex's Windows installer folder.
fn find_in(names: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        dirs.push(PathBuf::from(home).join(".local").join("bin"));
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(app_data).join("npm"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Programs").join("OpenAI").join("Codex").join("bin"));
    }
    names.iter().find_map(|n| dirs.iter().map(|d| d.join(n)).find(|p| p.is_file()))
}

/// The events in one `stream-json` line (none for lines the pane doesn't show).
pub fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match v.get("type").and_then(Value::as_str) {
        Some("system") if v.get("subtype").and_then(Value::as_str) == Some("init") => s(&v, "session_id").map(Event::Session).into_iter().collect(),
        Some("assistant") => {
            let mut out: Vec<Event> = v
                .pointer("/message/content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                            Some("text") => s(p, "text").filter(|t| !t.trim().is_empty()).map(|t| Event::Text(t.trim().to_string())),
                            Some("tool_use") => s(p, "name").map(|n| Event::Step(describe(&n, p.get("input").unwrap_or(&Value::Null)))),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            // What this step read: the whole conversation so far.
            if let Some(u) = v.pointer("/message/usage") {
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                out.push(Event::Context(n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens")));
            }
            out
        }
        Some("result") => {
            let mut out: Vec<Event> = s(&v, "session_id").map(Event::Session).into_iter().collect();
            let failed = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let text = s(&v, "result").map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
            if failed {
                out.push(Event::Done(Some(text.or_else(|| s(&v, "subtype")).unwrap_or_else(|| "Claude couldn't finish".into()))));
            } else {
                out.extend(text.map(Event::Answer));
                out.push(Event::Done(None));
            }
            out
        }
        _ => Vec::new(),
    }
}

/// A tool call in words, for the folded list of what Claude did.
pub fn describe(tool: &str, input: &Value) -> String {
    let name = tool.trim_start_matches("mcp__vectorcraft__");
    let slide = input.get("slide").or_else(|| input.get("index")).and_then(Value::as_u64).map(|n| n + 1);
    match name {
        "inspect_document" => "Read the presentation".into(),
        "inspect_slide" => slide.map_or_else(|| "Looked at a slide".into(), |n| format!("Looked at slide {n}")),
        "render_slide" => slide.map_or_else(|| "Checked how a slide looks".into(), |n| format!("Checked how slide {n} looks")),
        "list_commands" => "Looked up the commands".into(),
        "run_command" => input.get("command").and_then(Value::as_str).map_or_else(|| "Ran a command".into(), |c| format!("Ran {c}")),
        "batch" => match input.get("commands").and_then(Value::as_array).map(Vec::len) {
            Some(n) => format!("Ran {n} commands"),
            None => "Ran several commands".into(),
        },
        "add_slide" => "Added a slide".into(),
        "go_to_slide" => slide.map_or_else(|| "Went to a slide".into(), |n| format!("Went to slide {n}")),
        "add_shape" => "Added a shape".into(),
        "add_text_box" => "Added a text box".into(),
        "set_text" => "Changed text".into(),
        "insert_picture" => "Inserted a picture".into(),
        "insert_table" => "Inserted a table".into(),
        "insert_chart" => "Inserted a chart".into(),
        "new_presentation" => "Started a new presentation".into(),
        "open_presentation" => "Opened a presentation".into(),
        "save_presentation" => "Saved the presentation".into(),
        "export" => "Exported".into(),
        "screenshot" => "Looked at the window".into(),
        "select" => "Selected".into(),
        "select_tool" => "Picked a tool".into(),
        "pointer" => "Used the pointer".into(),
        "key" => "Pressed a key".into(),
        "type_text" => "Typed text".into(),
        "call_app" => "Asked the app".into(),
        other => {
            let words = other.replace('_', " ");
            let mut c = words.chars();
            c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
        }
    }
}

/// A run of inline Markdown: its text and how it is set.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
}

/// Inline Markdown (`**bold**`, `*italic*` or `_italic_`, `` `code` ``) as spans; anything else,
/// unmatched markers included, is plain text.
pub fn spans(line: &str) -> Vec<Span> {
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let (mut bold, mut italic) = (false, false);
    let mut cur = String::new();
    let flush = |out: &mut Vec<Span>, cur: &mut String, bold: bool, italic: bool, code: bool| {
        if !cur.is_empty() {
            out.push(Span { text: std::mem::take(cur), bold, italic, code });
        }
    };
    let closes = |from: usize, pat: &[char]| -> bool { (from..chars.len()).any(|j| chars.get(j..j + pat.len()).is_some_and(|w| w == pat)) };
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        if c == '`' && closes(i + 1, &['`']) {
            flush(&mut out, &mut cur, bold, italic, false);
            let end = (i + 1..chars.len()).find(|&j| chars.get(j) == Some(&'`')).unwrap_or(chars.len());
            let code: String = chars.get(i + 1..end).map(|c| c.iter().collect()).unwrap_or_default();
            out.push(Span { text: code, bold, italic, code: true });
            i = end + 1;
            continue;
        }
        if c == '*' && chars.get(i + 1) == Some(&'*') && (bold || closes(i + 2, &['*', '*'])) {
            flush(&mut out, &mut cur, bold, italic, false);
            bold = !bold;
            i += 2;
            continue;
        }
        let word_edge = |j: usize| j == 0 || chars.get(j - 1).is_none_or(|p| !p.is_alphanumeric());
        // An opening marker has text right after it and a closing one later; a closing marker
        // has text right before it.
        let opens = !italic && closes(i + 1, &[c]) && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != c);
        let shuts = italic && i > 0 && chars.get(i - 1).is_some_and(|p| !p.is_whitespace());
        if (c == '*' || (c == '_' && (italic || word_edge(i)))) && (opens || shuts) {
            flush(&mut out, &mut cur, bold, italic, false);
            italic = !italic;
            i += 1;
            continue;
        }
        cur.push(c);
        i += 1;
    }
    flush(&mut out, &mut cur, bold, italic, false);
    out
}

/// One line of the reply, as Markdown blocks go.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Heading(String),
    /// A list item: its marker ("•" or "3."), its nesting depth and its text.
    Item(String, usize, String),
    Quote(String),
    Code(String),
    Rule,
    Blank,
    Text(String),
}

/// The reply's Markdown, line by line (fenced code kept as it is).
pub fn blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut code: Option<Vec<String>> = None;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim_start().starts_with("```") {
            match code.take() {
                Some(lines) => out.push(Block::Code(lines.join("\n"))),
                None => code = Some(Vec::new()),
            }
            continue;
        }
        if let Some(lines) = code.as_mut() {
            lines.push(line.to_string());
            continue;
        }
        let trimmed = line.trim_start();
        let depth = (line.len() - trimmed.len()) / 2;
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ') {
            out.push(Block::Heading(trimmed.get(hashes + 1..).unwrap_or_default().trim().to_string()));
        } else if trimmed.is_empty() {
            out.push(Block::Blank);
        } else if matches!(trimmed, "---" | "***" | "___") {
            out.push(Block::Rule);
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).or_else(|| trimmed.strip_prefix("+ ")) {
            out.push(Block::Item("•".into(), depth, rest.to_string()));
        } else if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push(Block::Quote(rest.to_string()));
        } else {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            let after = trimmed.get(digits..).unwrap_or_default();
            match (digits, after.strip_prefix(". ").or_else(|| after.strip_prefix(") "))) {
                (1..=3, Some(rest)) => out.push(Block::Item(format!("{}.", trimmed.get(..digits).unwrap_or_default()), depth, rest.to_string())),
                _ => out.push(Block::Text(trimmed.to_string())),
            }
        }
    }
    if let Some(lines) = code {
        out.push(Block::Code(lines.join("\n")));
    }
    out
}

/// Draw inline Markdown wrapped to the pane.
fn rich(ui: &mut egui::Ui, text: &str, size: f32, color: egui::Color32, all_bold: bool) {
    let t = Tokens::get(ui.ctx());
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = ui.available_width();
    for sp in spans(text) {
        let font = if sp.code {
            egui::FontId::monospace(size - 1.0)
        } else if sp.bold || all_bold {
            crate::theme::semibold(size)
        } else {
            egui::FontId::proportional(size)
        };
        let format = egui::TextFormat {
            font_id: font,
            color,
            italics: sp.italic,
            background: if sp.code { t.hover } else { egui::Color32::TRANSPARENT },
            ..Default::default()
        };
        job.append(&sp.text, 0.0, format);
    }
    ui.add(egui::Label::new(job).wrap());
}

/// Draw a reply's Markdown: headings, lists, quotes, code, bold and italic.
pub fn markdown(ui: &mut egui::Ui, text: &str) {
    let t = Tokens::get(ui.ctx());
    let size = 13.5;
    for b in blocks(text) {
        match b {
            Block::Heading(h) => {
                ui.add_space(4.0);
                rich(ui, &h, size + 1.0, t.text, true);
            }
            Block::Item(marker, depth, rest) => {
                ui.horizontal_top(|ui| {
                    ui.add_space(4.0 + 14.0 * depth as f32);
                    ui.label(egui::RichText::new(marker).font(egui::FontId::proportional(size)).color(t.text_dim));
                    ui.vertical(|ui| rich(ui, &rest, size, t.text, false));
                });
            }
            Block::Quote(q) => {
                ui.horizontal_top(|ui| {
                    ui.add_space(6.0);
                    ui.vertical(|ui| rich(ui, &q, size, t.text_dim, false));
                });
            }
            Block::Code(c) => {
                egui::Frame::new().fill(t.hover).corner_radius(egui::CornerRadius::same(4)).inner_margin(egui::Margin::same(6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(c).monospace().size(size - 1.0).color(t.text));
                });
            }
            Block::Rule => {
                craft::ui::contract::Show::show(craft::ui::display::Divider::horizontal(), ui);
            }
            Block::Blank => ui.add_space(4.0),
            Block::Text(p) => rich(ui, &p, size, t.text, false),
        }
    }
}

/// Turns one line of an assistant's output into events.
type Parser = fn(&str) -> Vec<Event>;

/// Run the chosen assistant for a question.
fn launch(l: Launch) -> Result<Running, String> {
    if l.provider.is_api() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cfg = l.api.clone().unwrap_or_default();
            return api::launch(l, cfg);
        }
        #[cfg(target_arch = "wasm32")]
        return Err(format!("{} works in the desktop app", l.provider.label()));
    }
    let exe = l.provider.find().ok_or(l.provider.install_hint())?;
    let (args, prompt, parse): (Vec<String>, String, Parser) = match l.provider {
        Provider::Claude | Provider::Ollama | Provider::OpenAi | Provider::Gemini => (claude_args(&l), l.prompt.clone(), parse_line),
        Provider::Codex => {
            // Codex has no separate system prompt: the first question carries the instructions.
            let prompt = if l.session.is_none() { format!("{}\n\n{}", codex_instructions(), l.prompt) } else { l.prompt.clone() };
            (codex_args(&l), prompt, parse_codex_line)
        }
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(args)
        .current_dir(&l.work_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // CREATE_NO_WINDOW: no console window flashes up.
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("couldn't start {} ({}): {e}", l.provider.label(), exe.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(child));
    let (tx, rx) = channel();
    let err_text = Arc::new(Mutex::new(String::new()));
    if let Some(mut e) = stderr {
        let err_text = err_text.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = (&mut e).take(64 << 10).read_to_string(&mut s);
            if let Ok(mut t) = err_text.lock() {
                *t = s;
            }
        });
    }
    let waiter = child.clone();
    let provider = l.provider;
    std::thread::spawn(move || read_events(stdout, &tx, &waiter, &err_text, parse, provider));
    let killer = child;
    Ok(Running {
        events: rx,
        stop: Box::new(move || {
            if let Ok(mut c) = killer.lock() {
                let _ = c.kill();
            }
        }),
    })
}

fn read_events(
    stdout: Option<std::process::ChildStdout>,
    tx: &Sender<Event>,
    child: &Arc<Mutex<std::process::Child>>,
    err: &Arc<Mutex<String>>,
    parse: Parser,
    provider: Provider,
) {
    let mut finished = false;
    if let Some(out) = stdout {
        let mut reader = BufReader::new(out);
        loop {
            let mut buf = Vec::new();
            match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    for e in parse(String::from_utf8_lossy(&buf).trim()) {
                        finished |= matches!(e, Event::Done(_));
                        if tx.send(e).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
    let status = child.lock().ok().and_then(|mut c| c.wait().ok());
    if !finished {
        // Ended without a result: say why, from its error output when it gave one.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let text = err.lock().map(|t| t.trim().lines().take(3).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        let why = if !text.is_empty() {
            text
        } else if status.is_some_and(|s| s.success()) {
            format!("{} ended without an answer", provider.label())
        } else {
            format!("{} stopped: check it is signed in (Sign in, above)", provider.label())
        };
        let _ = tx.send(Event::Done(Some(why)));
    }
}

/// The settings of an assistant reached over HTTP: address, model, key (kept on this computer).
fn api_settings(a: &mut Assistant, ui: &mut egui::Ui) {
    let dim = ui.visuals().weak_text_color();
    let mut save = false;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        egui::Grid::new("assistant_api").num_columns(2).spacing([6.0, 4.0]).show(ui, |ui| {
            ui.label("Address");
            ui.add(egui::TextEdit::singleline(&mut a.api.url).desired_width(220.0));
            ui.end_row();
            ui.label("Model");
            let hint = if a.provider == Provider::Ollama { "the first one installed" } else { "" };
            ui.add(egui::TextEdit::singleline(&mut a.api.model).hint_text(hint).desired_width(220.0));
            ui.end_row();
            if a.provider != Provider::Ollama {
                ui.label("API key");
                ui.add(egui::TextEdit::singleline(&mut a.api.key).password(true).desired_width(220.0));
                ui.end_row();
            }
        });
        let note = if a.provider == Provider::Ollama {
            "Ollama runs the model on this computer: nothing you ask leaves it. Pick a model that can use tools (qwen3, llama3.1, mistral…)."
        } else {
            "Kept on this computer only: never synced and never saved in a file."
        };
        ui.label(egui::RichText::new(note).small().color(dim));
        ui.horizontal(|ui| {
            if craft::ui::contract::Show::show(craft::ui::buttons::Button::new("Save"), ui).clicked() {
                save = true;
            }
            if craft::ui::contract::Show::show(craft::ui::buttons::Button::new("Cancel"), ui).clicked() {
                a.load_api();
            }
            let page = a.provider.download_page();
            let get = if a.provider == Provider::Ollama { "Get Ollama" } else { "Get a key" };
            if ui.small_button(get).on_hover_text(page).clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(page));
            }
        });
    });
    if save {
        match a.save_api() {
            Ok(()) => a.api_open = false,
            Err(e) => a.messages.push(Msg { role: Role::Error, text: format!("Couldn't save the settings: {e}") }),
        }
    }
}

/// The colours the pane draws with, read from the visuals the craft theme installs (VectorCraft's own
/// `theme::Tokens` went with the move onto the craft UI framework).
struct Tokens {
    divider: egui::Color32,
    hover: egui::Color32,
    panel: egui::Color32,
    text: egui::Color32,
    text_dim: egui::Color32,
}

impl Tokens {
    fn get(ctx: &egui::Context) -> Self {
        let v = ctx.global_style().visuals.clone();
        Self {
            divider: v.widgets.noninteractive.bg_stroke.color,
            hover: v.widgets.hovered.weak_bg_fill,
            panel: v.panel_fill,
            text: v.text_color(),
            text_dim: v.weak_text_color(),
        }
    }
}

/// Window > Claude: the pane at the right of the window, beside the dock.
pub fn side_pane(app: &mut crate::VectorcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    egui::Panel::right("assistant_pane")
        .resizable(true)
        .default_size(340.0)
        .size_range(260.0..=560.0)
        .frame(egui::Frame::NONE.fill(t.panel).inner_margin(12).stroke(egui::Stroke::new(1.0, t.divider)))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("AI Assistant").font(crate::theme::semibold(15.0)).color(t.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if craft::ui::contract::Show::show(craft::ui::contract::Props::tooltip(craft::ui::buttons::Button::new("×"), "Close"), ui)
                        .clicked()
                    {
                        app.assistant_open = false;
                    }
                });
            });
            ui.add_space(6.0);
            pane(app, ui);
        });
}

/// Whether the message box has the keyboard. The window's shortcuts skip their key presses then: the box is a plain
/// text field the shortcut runtime does not see as typing, so a tool's letter or Delete acted on the document while a
/// message was typed.
pub(crate) fn typing_in_box(app: &crate::VectorcraftApp, ctx: &egui::Context) -> bool {
    app.assistant_open && app.assistant.input_id.is_some_and(|id| ctx.memory(|m| m.has_focus(id)))
}

/// The pane's contents (inside the task pane frame).
pub fn pane(app: &mut crate::VectorcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    // The conversation follows the document on screen (each file keeps its own).
    let doc = app.session.active().map(|d| (d.uid, d.path.clone()));
    let a = &mut app.assistant;
    if let Some((id, path)) = doc {
        a.follow_document(id, path.as_deref(), None);
    }
    a.poll(ui.ctx());
    a.poll_login();
    if !a.provider_read {
        // The assistant last chosen in any Craft app (ArtCraft/AI/settings.json), read once: a
        // later sign-in check doesn't take back a choice made since.
        a.provider_read = true;
        if let Some(p) = a.memory.as_ref().and_then(Store::provider_choice).as_deref().and_then(Provider::from_key) {
            a.provider = p;
            a.load_api();
        }
        if let Some(m) = a.memory.as_ref().and_then(Store::model_choice).as_deref().and_then(ClaudeModel::from_key) {
            a.model = m;
        }
    }
    if a.login == Login::Unchecked {
        if a.api.url.is_empty() {
            a.load_api();
        }
        a.check_login();
    }
    if a.login == Login::Checking {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    }
    ui.horizontal(|ui| {
        let mut chosen = a.provider;
        use craft::ui::contract::Show as _;
        let entries: Vec<craft::ui::contract::Entry<String>> =
            Provider::ALL.iter().map(|p| craft::ui::contract::Entry::new(p.key().to_string(), p.label())).collect();
        let picked = craft::ui::pickers::Select::new("Assistant", craft::ui::contract::Bind::given(chosen.key().to_string()), &entries).show(ui);
        if let Some(p) = picked.value().and_then(|key| Provider::from_key(key)) {
            chosen = p;
        }
        if chosen != a.provider {
            a.set_provider(chosen);
            if let Some(store) = &a.memory {
                store.set_provider_choice(chosen.key());
            }
        }
        if a.provider == Provider::Claude {
            let mut model = a.model;
            let models: Vec<craft::ui::contract::Entry<String>> =
                ClaudeModel::ALL.iter().map(|m| craft::ui::contract::Entry::new(m.key().to_string(), m.label())).collect();
            let picked = craft::ui::pickers::Select::new("Model", craft::ui::contract::Bind::given(model.key().to_string()), &models).show(ui);
            if let Some(m) = picked.value().and_then(|key| ClaudeModel::from_key(key)) {
                model = m;
            }
            if model != a.model {
                a.model = model;
                if let Some(store) = &a.memory {
                    store.set_model_choice(model.key());
                }
            }
        }
        let (text, sign_in) = match &a.login {
            Login::Unchecked | Login::Checking => ("Checking sign-in…".to_string(), false),
            Login::SignedIn(who) if a.provider.is_api() => (format!("Ready: {who}"), false),
            Login::SignedIn(who) => (format!("Signed in: {who}"), false),
            Login::SignedOut if a.provider.is_api() => ("No key yet".to_string(), true),
            Login::SignedOut => ("Not signed in".to_string(), true),
            Login::Missing => ("Not installed".to_string(), false),
            Login::Unknown(_) => ("Sign-in unknown".to_string(), true),
        };
        let colour = if matches!(a.login, Login::SignedIn(_)) { t.text_dim } else { egui::Color32::from_rgb(196, 43, 28) };
        let tip = match &a.login {
            Login::Missing => a.provider.install_hint().to_string(),
            Login::Unknown(why) => why.clone(),
            _ => String::new(),
        };
        let label = ui.label(egui::RichText::new(text).small().color(colour));
        if !tip.is_empty() {
            label.on_hover_text(tip);
        }
        if sign_in && a.provider.is_api() {
            // Nothing to sign in to: the key goes in Settings.
            if a.provider != Provider::Ollama && ui.small_button("Add key").clicked() {
                a.api_open = true;
            }
        } else if sign_in
            && ui.small_button("Sign in").clicked()
            && let Err(e) = a.sign_in()
        {
            a.messages.push(Msg { role: Role::Error, text: e });
        }
        if a.provider.is_api() && ui.small_button("Settings").on_hover_text("Address, model and key").clicked() {
            a.api_open = !a.api_open;
        }
        if matches!(a.login, Login::Missing)
            && ui.small_button("Install").on_hover_text(a.provider.install_hint()).clicked()
            && let Err(e) = a.install()
        {
            a.messages.push(Msg { role: Role::Error, text: e });
        }
        if ui.small_button("↻").on_hover_text("Check the sign-in again").clicked() {
            a.check_login();
        }
    });
    if a.provider.is_api() && a.api_open {
        api_settings(a, ui);
    }
    ui.add_space(4.0);
    let name = a.provider.name();
    let intro = "Ask Claude or ChatGPT to draw or change the open artwork, arrange or style its objects, or describe it. Changes appear here as they are made and can be undone.";
    let intro = intro.replace("Claude", name);
    let working = "Claude is working…";
    let working = working.replace("Claude", name);
    let ask = "Ask Claude…";
    let ask = ask.replace("Claude", name);
    // The input box and its buttons stay at the bottom of the pane, however tall the box grows;
    // the conversation scrolls in the room above them.
    let mut send = false;
    egui::Panel::bottom("assistant_input").resizable(false).show_separator_line(false).frame(egui::Frame::NONE).show(ui, |ui| {
        craft::ui::contract::Show::show(craft::ui::display::Divider::horizontal(), ui);
        let busy = a.busy();
        let edit = egui::TextEdit::multiline(&mut a.input).hint_text(ask).desired_rows(2).desired_width(f32::INFINITY);
        // The box stays editable while the assistant works: a disabled box drops the keyboard
        // focus, and the keys typed next went to the document and the app's shortcuts instead.
        let resp = egui::ScrollArea::vertical().id_salt("assistant_input_box").max_height(160.0).show(ui, |ui| ui.add(edit)).inner;
        a.input_id = Some(resp.id);
        let enter = resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
        if enter {
            // Enter sends; Shift+Enter is a new line. Drop the newline the key typed.
            while a.input.ends_with('\n') {
                a.input.pop();
            }
        }
        // Enter while the assistant works keeps the text for when it is done.
        send = enter && !busy;
        ui.horizontal(|ui| {
            if a.busy() {
                if craft::ui::contract::Show::show(craft::ui::buttons::Button::new("Stop"), ui).clicked() {
                    a.stop();
                }
            } else if ui.add_enabled(!a.input.trim().is_empty(), egui::Button::new("Send")).clicked() {
                send = true;
            }
            if a.can_save_with_file() {
                let mut on = a.save_with_file();
                let tip = "Also keep this conversation inside the file when it is saved, so it opens with the file on another computer. Off: kept only on this computer.";
                if ui.checkbox(&mut on, "Save chat with file").on_hover_text(tip).changed() {
                    a.set_save_with_file(on);
                }
            }
            if ui.add_enabled(!a.messages.is_empty(), egui::Button::new("New chat")).clicked() {
                a.new_chat();
            }
        });
    });
    egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
        if a.messages.is_empty() {
            ui.label(egui::RichText::new(intro).color(t.text_dim));
        }
        for (i, m) in a.messages.iter().enumerate() {
            match m.role {
                Role::User => {
                    egui::Frame::new().fill(t.hover).corner_radius(egui::CornerRadius::same(8)).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(&m.text);
                    });
                }
                Role::Claude => markdown(ui, &m.text),
                Role::Work => {
                    // What Claude did, folded to one line ("5 steps"); open it to see them.
                    let n = m.text.lines().count();
                    let title = if n == 1 { "1 step".to_string() } else { format!("{n} steps") };
                    egui::CollapsingHeader::new(egui::RichText::new(title).small().color(t.text_dim)).id_salt(("assistant_work", i)).show(ui, |ui| {
                        for l in m.text.lines() {
                            ui.label(egui::RichText::new(format!("· {l}")).small().color(t.text_dim));
                        }
                    });
                }
                Role::Error => {
                    ui.label(egui::RichText::new(&m.text).color(egui::Color32::from_rgb(196, 43, 28)));
                }
            }
            ui.add_space(6.0);
        }
        if a.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new(working).color(t.text_dim));
            });
        }
    });
    if send {
        a.send(ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_json_lines_become_events() {
        assert_eq!(parse_line(r#"{"type":"system","subtype":"init","session_id":"abc","tools":[]}"#), vec![Event::Session("abc".into())]);
        let a = r#"{"type":"assistant","message":{"content":[{"type":"text","text":" Đã thêm slide. "},{"type":"tool_use","name":"mcp__vectorcraft__add_slide","input":{}}]}}"#;
        assert_eq!(parse_line(a), vec![Event::Text("Đã thêm slide.".into()), Event::Step("Added a slide".into())]);
        // A step's usage says how much of the conversation it read.
        let u = r#"{"type":"assistant","message":{"content":[],"usage":{"input_tokens":3,"cache_creation_input_tokens":100,"cache_read_input_tokens":2000}}}"#;
        assert_eq!(parse_line(u), vec![Event::Context(2103)]);
        assert_eq!(
            parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":" Xong. ","session_id":"abc"}"#),
            vec![Event::Session("abc".into()), Event::Answer("Xong.".into()), Event::Done(None)]
        );
        assert_eq!(parse_line(r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#), vec![Event::Done(Some("error_max_turns".into()))]);
        for junk in ["", "not json", "{}", r#"{"type":"user"}"#, r#"{"type":"assistant","message":{}}"#, "[1,2]"] {
            assert!(parse_line(junk).is_empty(), "{junk}");
        }
    }

    #[test]
    fn claude_gets_only_the_vectorcraft_tools() {
        let l = Launch {
            prompt: "x".into(),
            session: Some("s1".into()),
            mcp_config: PathBuf::from("m.json"),
            work_dir: PathBuf::from("."),
            provider: Provider::Claude,
            server: McpServer::default(),
            api: None,
            model: ClaudeModel::default(),
        };
        let a = claude_args(&l);
        assert!(a.windows(2).any(|w| w[0] == "--model" && w[1] == "sonnet"), "Sonnet unless chosen: {a:?}");
        assert!(a.windows(2).any(|w| w[0] == "--settings" && w[1] == r#"{"effortLevel":"low"}"#), "{a:?}");
        let has = |pair: [&str; 2]| a.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        assert!(has(["--allowedTools", "mcp__vectorcraft"]) && has(["--mcp-config", "m.json"]) && has(["--resume", "s1"]));
        for t in ["Bash", "Read", "Write", "Edit", "WebFetch"] {
            assert!(a.contains(&t.to_string()), "{t} refused");
        }
        assert!(!a.iter().any(|x| x == "x"), "the prompt goes in on stdin, not the command line");
        let cfg = mcp_config(Path::new("C:/VectorCraft/vectorcraft-cli.exe"), 4567, "tok");
        assert_eq!(cfg.pointer("/mcpServers/vectorcraft/args/2").and_then(Value::as_str), Some("127.0.0.1:4567"));
        assert_eq!(cfg.pointer("/mcpServers/vectorcraft/env/VECTORCRAFT_CONTROL_TOKEN").and_then(Value::as_str), Some("tok"));
    }

    /// The pane end to end with a stand-in for Claude Code: the question goes out with the MCP
    /// configuration for this window's channel, and the reply, its steps and the conversation id
    /// come back into the pane.
    #[test]
    fn a_question_comes_back_as_a_reply_with_its_steps() {
        let mut app = crate::VectorcraftApp::new(vectorcraft_engine::Session::new(), crate::Services::default());
        let (_ctl_tx, ctl_rx) = channel();
        let ctl_rx = Mutex::new(Some(ctl_rx));
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let seen = tokens.clone();
        app.assistant.starter = Some(Box::new(move |_, token| {
            if let Ok(mut t) = seen.lock() {
                t.push(token.to_string());
            }
            ctl_rx.lock().ok().and_then(|mut r| r.take()).map(|rx| (4567, rx))
        }));
        app.assistant.cli = Some(PathBuf::from("vectorcraft-cli"));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        app.assistant.launcher = Arc::new(move |l: Launch| {
            let config = std::fs::read_to_string(&l.mcp_config).map_err(|e| e.to_string())?;
            if let Ok(mut a) = log.lock() {
                a.push((l.prompt.clone(), l.session.clone(), config));
            }
            let (tx, rx) = channel();
            for e in [
                Event::Session("s1".into()),
                Event::Text("Để tôi xem slide.".into()),
                Event::Step("Added a slide".into()),
                Event::Answer("Đã thêm slide tiêu đề.".into()),
                Event::Done(None),
            ] {
                let _ = tx.send(e);
            }
            Ok(Running { events: rx, stop: Box::new(|| {}) })
        });
        let ctx = egui::Context::default();
        app.assistant.input = "Thêm slide tiêu đề".into();
        app.assistant.send(&ctx);
        app.assistant.poll(&ctx);
        let roles: Vec<Role> = app.assistant.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Work, Role::Claude]);
        assert_eq!(app.assistant.messages[1].text.lines().count(), 2, "the note and the step fold into one entry");
        assert_eq!(app.assistant.messages[2].text, "Đã thêm slide tiêu đề.");
        assert!(!app.assistant.busy() && app.assistant.input.is_empty());
        assert!(app.assistant.control_rx.is_some(), "the pane's channel is open");
        // A second question continues the conversation, on the same channel.
        app.assistant.input = "Đổi màu nền".into();
        app.assistant.send(&ctx);
        app.assistant.poll(&ctx);
        let asked = asked.lock().map(|a| a.clone()).unwrap_or_default();
        assert_eq!(asked.len(), 2);
        assert_eq!((asked[0].1.as_deref(), asked[1].1.as_deref()), (None, Some("s1")));
        let token = tokens.lock().map(|t| t.clone()).unwrap_or_default();
        assert_eq!(token.len(), 1, "one channel for the app's run");
        assert!(asked[0].2.contains("127.0.0.1:4567") && asked[0].2.contains(&token[0]), "{}", asked[0].2);
        app.assistant.new_chat();
        assert!(app.assistant.messages.is_empty() && app.assistant.session.is_none());
    }

    #[test]
    fn without_the_desktop_app_the_pane_says_so() {
        let mut a = Assistant::default();
        a.input = "hello".into();
        a.send(&egui::Context::default());
        assert_eq!(a.messages.last().map(|m| m.role), Some(Role::Error));
        assert!(!a.busy());
    }

    #[test]
    fn codex_gets_json_a_read_only_sandbox_and_only_the_vectorcraft_server() {
        let server = McpServer {
            command: PathBuf::from(r"C:\Program Files\App\vectorcraft-cli.exe"),
            args: vec!["mcp".into(), "--app".into(), "4242".into()],
            env: vec![("VECTORCRAFT_CONTROL_TOKEN".into(), "t\"k".into())],
        };
        let l = Launch {
            prompt: "x".into(),
            session: None,
            mcp_config: PathBuf::from("m.json"),
            work_dir: PathBuf::from("."),
            provider: Provider::Codex,
            server,
            api: None,
            model: ClaudeModel::default(),
        };
        let a = codex_args(&l);
        assert_eq!(&a[..6], ["exec", "--json", "--skip-git-repo-check", "--ignore-user-config", "--sandbox", "read-only"]);
        assert!(a.contains(&"approval_policy=\"never\"".to_string()));
        assert!(a.contains(&"model_reasoning_effort=\"low\"".to_string()), "{a:?}");
        assert!(a.contains(&r#"mcp_servers.vectorcraft.command="C:\\Program Files\\App\\vectorcraft-cli.exe""#.to_string()), "{a:?}");
        assert!(a.contains(&r#"mcp_servers.vectorcraft.args=["mcp","--app","4242"]"#.to_string()), "{a:?}");
        assert!(
            a.contains(&r#"mcp_servers.vectorcraft.default_tools_approval_mode="approve""#.to_string()),
            "the app's tools may change the document: {a:?}"
        );
        assert!(a.contains(&r#"mcp_servers.vectorcraft.env={VECTORCRAFT_CONTROL_TOKEN="t\"k"}"#.to_string()), "{a:?}");
        assert_eq!(a.last().map(String::as_str), Some("-"), "the prompt comes on stdin");
        assert!(!a.contains(&"resume".to_string()));
        // A conversation goes on with `resume <id>`, before the stdin marker.
        let a = codex_args(&Launch { session: Some("01a1".into()), ..l });
        assert_eq!(&a[a.len() - 3..], ["resume", "01a1", "-"]);
        assert!(codex_instructions().contains("vectorcraft tools"));
    }

    /// Lines as `codex exec --json` writes them (codex-cli 0.154).
    #[test]
    fn codex_json_lines_become_events() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"01a14ee5-0526"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"I'll look."}}"#,
            r#"{"type":"item.started","item":{"id":"item_1","type":"mcp_tool_call","server":"vectorcraft","tool":"doc_list","arguments":{},"result":null,"error":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"mcp_tool_call","server":"vectorcraft","tool":"doc_list","arguments":{},"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"There are **0 documents open**."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#,
        ];
        let events: Vec<Event> = lines.iter().flat_map(|l| parse_codex_line(l)).collect();
        assert_eq!(events[0], Event::Session("01a14ee5-0526".into()));
        assert_eq!(events[1], Event::Text("I'll look.".into()));
        assert!(matches!(&events[2], Event::Step(_)), "{events:?}");
        assert_eq!(events[3], Event::Text("There are **0 documents open**.".into()));
        assert_eq!(events[4], Event::Context(1));
        assert_eq!(events[5], Event::Done(None));
        assert_eq!(events.len(), 6, "a finished tool call adds nothing");
        assert_eq!(parse_codex_line(r#"{"type":"turn.failed","error":{"message":"usage limit"}}"#), vec![Event::Done(Some("usage limit".into()))]);
        assert_eq!(parse_codex_line(r#"{"type":"error","message":"stream closed"}"#), vec![Event::Done(Some("stream closed".into()))]);
        for junk in ["", "not json", "{}", "[1]"] {
            assert!(parse_codex_line(junk).is_empty(), "{junk:?}");
        }
    }

    #[test]
    fn sign_in_status_is_read_from_both_programs() {
        assert_eq!(parse_claude_status(r#"{"loggedIn": true, "authMethod": "claude.ai", "email": "a@b.c"}"#), Login::SignedIn("a@b.c".into()));
        assert_eq!(parse_claude_status(r#"{"loggedIn": false}"#), Login::SignedOut);
        assert!(matches!(parse_claude_status("error: unknown command"), Login::Unknown(_)));
        assert_eq!(parse_codex_status("Logged in using ChatGPT\n"), Login::SignedIn("ChatGPT".into()));
        assert_eq!(parse_codex_status("Logged in using an API key - sk-***\n"), Login::SignedIn("an API key - sk-***".into()));
        assert_eq!(parse_codex_status("Not logged in\n"), Login::SignedOut);
        assert!(matches!(parse_codex_status("boom"), Login::Unknown(_)));
        assert_eq!(Provider::from_key("codex"), Some(Provider::Codex));
        assert_eq!(Provider::from_key(Provider::Claude.key()), Some(Provider::Claude));
        assert_eq!(Provider::from_key("other"), None);
        assert!(Provider::Claude.install_script().is_some_and(|s| s.contains("https://claude.ai/install.ps1")));
        assert!(Provider::ALL.iter().all(|p| p.download_page().starts_with("https://")));
    }

    #[test]
    fn switching_assistant_starts_a_new_conversation() {
        let mut a = Assistant::default();
        a.session = Some("s".into());
        a.messages.push(Msg { role: Role::User, text: "hi".into() });
        a.set_provider(Provider::Codex);
        assert_eq!(
            (a.provider, a.session.as_deref(), a.messages.len()),
            (Provider::Codex, None, 1),
            "the messages stay, as the new conversation's recap"
        );
        assert_eq!(a.login, Login::Checking);
    }

    #[test]
    fn tool_calls_read_as_words() {
        assert_eq!(describe("mcp__vectorcraft__run_command", &json!({"command": "slide.new"})), "Ran slide.new");
        assert_eq!(describe("mcp__vectorcraft__render_slide", &json!({"slide": 2})), "Checked how slide 3 looks");
        assert_eq!(describe("mcp__vectorcraft__batch", &json!({"commands": [1, 2, 3]})), "Ran 3 commands");
        assert_eq!(describe("mcp__vectorcraft__set_layout_name", &Value::Null), "Set layout name");
    }

    #[test]
    fn replies_are_read_as_markdown() {
        let b = |t: &str, bold: bool, italic: bool, code: bool| Span { text: t.into(), bold, italic, code };
        assert_eq!(
            spans("Đã **thêm** slide `slide.new` và *sửa* tiêu đề"),
            vec![
                b("Đã ", false, false, false),
                b("thêm", true, false, false),
                b(" slide ", false, false, false),
                b("slide.new", false, false, true),
                b(" và ", false, false, false),
                b("sửa", false, true, false),
                b(" tiêu đề", false, false, false),
            ]
        );
        // Unmatched markers and snake_case stay as they are.
        assert_eq!(spans("2 * 3 = 6, a_b_c, **x"), vec![b("2 * 3 = 6, a_b_c, **x", false, false, false)]);
        assert_eq!(
            blocks("## Kết quả\n\n- Slide 1\n  - Tiêu đề\n2. Hai\n> ghi chú\n---\n```\ncode\n```\nXong."),
            vec![
                Block::Heading("Kết quả".into()),
                Block::Blank,
                Block::Item("•".into(), 0, "Slide 1".into()),
                Block::Item("•".into(), 1, "Tiêu đề".into()),
                Block::Item("2.".into(), 0, "Hai".into()),
                Block::Quote("ghi chú".into()),
                Block::Rule,
                Block::Code("code".into()),
                Block::Text("Xong.".into()),
            ]
        );
    }

    #[test]
    fn tokens_are_long_and_differ() {
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
