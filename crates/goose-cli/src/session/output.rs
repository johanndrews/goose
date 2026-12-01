use crate::session::builder::ExtensionFailure;
use anstream::{adapter::strip_str, eprintln, println};
use bat::WrappingMode;
use chrono::{DateTime, Local};
use console::{measure_text_width, style, Color, StyledObject, Term};
use goose::agents::platform_extensions::todo::TODO_WRITE_TOOL_NAME_COMPLETE;
use goose::config::Config;
use goose::conversation::message::{
    ActionRequiredData, Message, MessageContent, SystemNotificationContent, SystemNotificationType,
    ToolNameParts, ToolRequest, ToolResponse,
};
use goose::output_token_limit::{OutputTokenLimit, OutputTokenLimitTracker};
use goose::providers::canonical_cost::estimate_model_cost;
#[cfg(target_os = "windows")]
use goose::subprocess::SubprocessExt;
use goose::utils::safe_truncate;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use oi_kit_agent::final_output::FINAL_OUTPUT_TOOL_NAME;
use oi_kit_providers::conversation::token_usage::Usage;
use rmcp::model::{CallToolRequestParams, ContentBlock, JsonObject, PromptArgument, Role};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::io::{Error, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use super::streaming_buffer::MarkdownBuffer;
use super::tool_activity::{self, ToolActivity};

pub const DEFAULT_MIN_PRIORITY: f32 = 0.0;
pub const DEFAULT_CLI_LIGHT_THEME: &str = "GitHub";
pub const DEFAULT_CLI_DARK_THEME: &str = "zenburn";
const OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit and may be incomplete.";
const EMPTY_OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit before returning content.";
const REASONING_OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Reasoning used the model's output-token budget before producing an answer. Resend your message or run /compact to continue.";

/// Whether the last thing written through [`emit`]/[`emit_raw`] left the
/// cursor at column 0. The runtime is multi-threaded, so this is a global
/// atomic rather than a `thread_local` — the task doing the writing can
/// migrate between worker threads across `.await` points.
static AT_LINE_START: AtomicBool = AtomicBool::new(true);

/// The line-start flag after writing `text` raw (no implicit trailing
/// newline), given whether the cursor was already there. Pure so the edge
/// cases are testable without a terminal: empty writes change nothing, and
/// only a trailing newline moves the cursor back to column 0.
fn cursor_at_line_start_after_raw(text: &str, was_at_line_start: bool) -> bool {
    if text.is_empty() {
        was_at_line_start
    } else {
        text.ends_with('\n')
    }
}

fn emit(line: &str) {
    match super::turn_input::hold_output() {
        Some(mut hold) => hold.write_line(line),
        None => println!("{}", line),
    }
    AT_LINE_START.store(true, Ordering::Relaxed);
}

fn emit_raw(text: &str) {
    match super::turn_input::hold_output() {
        Some(mut hold) => hold.write_raw(text),
        None => print!("{}", text),
    }
    let was_at_line_start = AT_LINE_START.load(Ordering::Relaxed);
    AT_LINE_START.store(
        cursor_at_line_start_after_raw(text, was_at_line_start),
        Ordering::Relaxed,
    );
}

/// Breaks the current line first if the last write left the cursor mid-line
/// (e.g. streamed assistant text with no trailing newline), so compact tool
/// lines always start at column 0. A no-op when already at line start, so
/// consecutive tool lines stay dense.
fn ensure_line_start() {
    if !AT_LINE_START.load(Ordering::Relaxed) {
        emit("");
    }
}

fn accent<T: Display>(value: T) -> StyledObject<T> {
    style(value).cyan()
}

fn success<T: Display>(value: T) -> StyledObject<T> {
    style(value).green()
}

fn warning<T: Display>(value: T) -> StyledObject<T> {
    style(value).yellow()
}

fn danger<T: Display>(value: T) -> StyledObject<T> {
    style(value).red()
}

/// The marker in front of the user's own input. ASCII on purpose, like the
/// turn-input prompt: a glyph the terminal renders wider than `unicode-width`
/// measures breaks the column budgets computed against it.
const USER_INPUT_MARKER: &str = ">";

/// The look of the user's own input in the transcript: [`USER_INPUT_MARKER`]
/// and the text both in the accent color, one marker per line so a multi-line
/// message stays marked all the way down.
pub(super) fn user_input_line(text: &str) -> String {
    text.lines()
        .map(|line| format!("{} {}", accent(USER_INPUT_MARKER), accent(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

// Re-export theme for use in main
#[derive(Clone, Copy)]
pub enum Theme {
    Light,
    Dark,
    Ansi,
}

impl Theme {
    fn as_str(&self) -> String {
        match self {
            Theme::Light => Config::global()
                .get_param::<String>("GOOSE_CLI_LIGHT_THEME")
                .unwrap_or(DEFAULT_CLI_LIGHT_THEME.to_string()),
            Theme::Dark => Config::global()
                .get_param::<String>("GOOSE_CLI_DARK_THEME")
                .unwrap_or(DEFAULT_CLI_DARK_THEME.to_string()),
            Theme::Ansi => "base16".to_string(),
        }
    }

    fn from_config_str(val: &str) -> Self {
        if val.eq_ignore_ascii_case("light") {
            Theme::Light
        } else if val.eq_ignore_ascii_case("ansi") {
            Theme::Ansi
        } else {
            Theme::Dark
        }
    }

    fn as_config_string(&self) -> String {
        match self {
            Theme::Light => "light".to_string(),
            Theme::Dark => "dark".to_string(),
            Theme::Ansi => "ansi".to_string(),
        }
    }
}

thread_local! {
    static CURRENT_THEME: RefCell<Theme> = RefCell::new(
        std::env::var("GOOSE_CLI_THEME").ok()
            .map(|val| Theme::from_config_str(&val))
            .unwrap_or_else(||
                Config::global().get_param::<String>("GOOSE_CLI_THEME").ok()
                    .map(|val| Theme::from_config_str(&val))
                    .unwrap_or(Theme::Ansi)
            )
    );
    static SHOW_FULL_TOOL_OUTPUT: RefCell<bool> = RefCell::new(
        Config::global().get_param::<bool>("GOOSE_SHOW_FULL_OUTPUT").unwrap_or(false)
    );
}

pub fn set_theme(theme: Theme) {
    let config = Config::global();
    config
        .set_param("GOOSE_CLI_THEME", theme.as_config_string())
        .expect("Failed to set theme");
    CURRENT_THEME.with(|t| *t.borrow_mut() = theme);

    let config = Config::global();
    let theme_str = match theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
        Theme::Ansi => "ansi",
    };

    if let Err(e) = config.set_param("GOOSE_CLI_THEME", theme_str) {
        eprintln!("Failed to save theme setting to config: {}", e);
    }
}

/// Ring the terminal bell so an unfocused terminal can badge or chime.
/// Opt-in via `GOOSE_CLI_BELL=true` (environment or config); terminals
/// decide how to surface it, typically only when the window lacks focus.
pub fn emit_attention_bell() {
    if !bell_enabled() {
        return;
    }
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return;
    }
    let _ = stdout.write_all(b"\x07");
    let _ = stdout.flush();
}

fn bell_enabled() -> bool {
    Config::global()
        .get_param::<bool>("GOOSE_CLI_BELL")
        .unwrap_or(false)
}

pub fn get_theme() -> Theme {
    CURRENT_THEME.with(|t| *t.borrow())
}

pub fn toggle_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| {
        let mut val = s.borrow_mut();
        *val = !*val;
        *val
    })
}

pub fn get_show_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| *s.borrow())
}

// Simple wrapper around spinner to manage its state
#[derive(Default)]
pub struct ThinkingIndicator {
    spinner: Option<cliclack::ProgressBar>,
}

impl ThinkingIndicator {
    pub fn show(&mut self) {
        let spinner = cliclack::spinner();
        let hint = style("(Ctrl+C to interrupt)").dim();
        if Config::global()
            .get_param("RANDOM_THINKING_MESSAGES")
            .unwrap_or(true)
        {
            spinner.start(format!(
                "{}...  {}",
                super::thinking::get_random_thinking_message(),
                hint,
            ));
        } else {
            spinner.start(format!("Thinking...  {}", hint));
        }
        self.spinner = Some(spinner);
    }

    pub fn hide(&mut self) {
        if let Some(spinner) = self.spinner.take() {
            spinner.stop("");
        }
    }

    pub fn is_shown(&self) -> bool {
        self.spinner.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct PromptInfo {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Option<Vec<PromptArgument>>,
    pub extension: Option<String>,
}

// Global thinking indicator. Shared rather than thread-local: the turn input
// reader hides it from its own thread when the user starts typing, since the
// spinner and the prompt would otherwise fight over the same terminal line.
static THINKING: Mutex<ThinkingIndicator> = Mutex::new(ThinkingIndicator { spinner: None });

pub fn show_thinking() {
    if std::io::stdout().is_terminal() && !super::turn_input::prompt_owns_the_line() {
        THINKING.lock().unwrap().show();
    }
}

pub fn hide_thinking() {
    if std::io::stdout().is_terminal() {
        THINKING.lock().unwrap().hide();
    }
}

/// Clone of the active session's `McpSpinners::multi_bar`, if any. Mirrors
/// `THINKING`: the turn-input reader has no reference to the session's
/// `McpSpinners`, but still needs to hide its progress bars the instant the
/// user starts typing, since they share the terminal line with the prompt.
static MCP_PROGRESS: Mutex<Option<MultiProgress>> = Mutex::new(None);

/// Hides any MCP progress spinner immediately, mirroring `hide_thinking()`.
/// Called from the turn-input reader when the user starts typing; `McpSpinners`
/// itself also checks `turn_input::prompt_owns_the_line()` before every draw,
/// so this only needs to cover the moment typing starts, not every tick.
pub fn hide_progress() {
    if let Some(multi) = MCP_PROGRESS.lock().unwrap().as_ref() {
        let _ = multi.clear();
        multi.set_draw_target(ProgressDrawTarget::hidden());
    }
}

pub fn show_loading_extensions_background() {
    eprintln!(
        "  {}",
        style("⏳ loading extensions in background...").dim()
    );
}

pub fn show_waiting_for_extensions() {
    eprintln!(
        "  {}",
        style("⏳ waiting for extensions to finish loading...").dim()
    );
}

pub fn show_extensions_ready() {
    eprintln!("  {}", style("✓ extensions ready").green());
}

pub fn show_extension_failures(failures: &[ExtensionFailure]) {
    for failure in failures {
        eprintln!(
            "{}",
            style(format!(
                "  ⚠ Failed to start extension '{}' ({}), continuing without it",
                failure.label, failure.error
            ))
            .yellow()
        );
        eprintln!(
            "{}",
            style(format!(
                "    Hint: ask goose to help debug the '{}' extension",
                failure.label
            ))
            .dim()
        );
    }
}

pub fn run_status_hook(status: &str) {
    if let Ok(hook) = Config::global().get_param::<String>("GOOSE_STATUS_HOOK") {
        let status = status.to_string();
        std::thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let result = std::process::Command::new("cmd")
                .arg("/C")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .set_no_window()
                .status();

            #[cfg(not(target_os = "windows"))]
            let result = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();

            let _ = result;
        });
    }
}

pub fn is_showing_thinking() -> bool {
    THINKING.lock().unwrap().is_shown()
}

pub fn set_thinking_message(s: &String) {
    if std::io::stdout().is_terminal() {
        if let Some(spinner) = THINKING.lock().unwrap().spinner.as_mut() {
            spinner.set_message(s);
        }
    }
}

const LEGACY_FINAL_OUTPUT_TOOL_NAME: &str = "recipe__final_output";

fn is_final_output_request(req: &ToolRequest) -> bool {
    req.tool_call.as_ref().is_ok_and(|call| {
        call.name == FINAL_OUTPUT_TOOL_NAME || call.name == LEGACY_FINAL_OUTPUT_TOOL_NAME
    })
}

pub fn render_message(message: &Message, debug: bool, activity: Option<&mut ToolActivity>) {
    render_message_with_state(
        message,
        debug,
        &mut OutputTokenLimitTracker::default(),
        activity,
    );
}

pub fn render_message_with_state(
    message: &Message,
    debug: bool,
    output_limit: &mut OutputTokenLimitTracker,
    mut activity: Option<&mut ToolActivity>,
) {
    let limit = output_limit.observe(message);
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation { tool_name, .. } => emit(&format!(
                    "action_required(tool_confirmation): {}",
                    tool_name
                )),
                ActionRequiredData::Elicitation { message, .. } => {
                    emit(&format!("action_required(elicitation): {}", message))
                }
                ActionRequiredData::ElicitationResponse { id, .. } => {
                    emit(&format!("action_required(elicitation_response): {}", id))
                }
                ActionRequiredData::ToolConfirmationResponse { id, .. } => emit(&format!(
                    "action_required(tool_confirmation_response): {}",
                    id
                )),
            },
            MessageContent::Text(text) => {
                if message.role == Role::User {
                    emit(&user_input_line(&text.text));
                } else {
                    print_markdown(&text.text, theme);
                }
            }
            // Upstream hides the final_output call from the transcript (#13382) — it is
            // for the model, not the reader.
            MessageContent::ToolRequest(req) if is_final_output_request(req) => {}
            MessageContent::ToolRequest(req) => {
                render_tool_request(req, theme, debug, activity.as_deref_mut())
            }
            MessageContent::ToolResponse(resp) => {
                render_tool_response(resp, debug, activity.as_deref_mut())
            }
            MessageContent::Image(image) => {
                emit(&format!(
                    "Image: [data: {}, type: {}]",
                    image.data, image.mime_type
                ));
            }
            MessageContent::Thinking(t) => render_thinking(&t.thinking, theme),
            MessageContent::RedactedThinking(_) => {
                emit(&format!("\n{}", style("Thinking:").dim().italic()));
                print_markdown("Thinking was redacted", theme);
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        hide_thinking();
                        emit(&format!("\n{} {}", style("·").dim(), notification.msg));
                    }
                    SystemNotificationType::CreditsExhausted => {
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                hide_thinking();
                emit(&format!("\n{} {}", danger("error:").bold(), error.message));
            }
            _ => {
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if let Some(limit) = limit {
        println!("\n{}", warning(output_token_limit_warning(limit)));
    }
    let _ = std::io::stdout().flush();
}

/// Render a streaming message, using a buffer to accumulate text content
/// and only render when markdown constructs are complete.
pub fn render_message_streaming(
    message: &Message,
    buffer: &mut MarkdownBuffer,
    thinking_header_shown: &mut bool,
    output_limit: &mut OutputTokenLimitTracker,
    debug: bool,
    mut activity: Option<&mut ToolActivity>,
) {
    let limit = output_limit.observe(message);
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        if !matches!(content, MessageContent::Thinking(_)) {
            if *thinking_header_shown {
                emit("");
            }
            *thinking_header_shown = false;
        }

        match content {
            MessageContent::Text(text) => {
                if message.role == Role::User {
                    flush_markdown_buffer(buffer, theme);
                    emit(&user_input_line(&text.text));
                } else if let Some(safe_content) = buffer.push(&text.text) {
                    print_markdown(&safe_content, theme);
                }
            }
            MessageContent::ToolRequest(req) if is_final_output_request(req) => {}
            MessageContent::ToolRequest(req) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_request(req, theme, debug, activity.as_deref_mut());
            }
            MessageContent::ToolResponse(resp) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_response(resp, debug, activity.as_deref_mut());
            }
            MessageContent::ActionRequired(action) => {
                flush_markdown_buffer(buffer, theme);
                match &action.data {
                    ActionRequiredData::ToolConfirmation { tool_name, .. } => emit(&format!(
                        "action_required(tool_confirmation): {}",
                        tool_name
                    )),
                    ActionRequiredData::Elicitation { message, .. } => {
                        emit(&format!("action_required(elicitation): {}", message))
                    }
                    ActionRequiredData::ElicitationResponse { id, .. } => {
                        emit(&format!("action_required(elicitation_response): {}", id))
                    }
                    ActionRequiredData::ToolConfirmationResponse { id, .. } => emit(&format!(
                        "action_required(tool_confirmation_response): {}",
                        id
                    )),
                }
            }
            MessageContent::Image(image) => {
                flush_markdown_buffer(buffer, theme);
                emit(&format!(
                    "Image: [data: {}, type: {}]",
                    image.data, image.mime_type
                ));
            }
            MessageContent::Thinking(t) => {
                render_thinking_streaming(&t.thinking, buffer, thinking_header_shown, theme);
            }
            MessageContent::RedactedThinking(_) => {
                flush_markdown_buffer(buffer, theme);
                emit(&format!("\n{}", style("Thinking:").dim().italic()));
                print_markdown("Thinking was redacted", theme);
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        flush_markdown_buffer(buffer, theme);
                        hide_thinking();
                        emit(&format!("\n{} {}", style("·").dim(), notification.msg));
                    }
                    SystemNotificationType::CreditsExhausted => {
                        flush_markdown_buffer(buffer, theme);
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                flush_markdown_buffer(buffer, theme);
                hide_thinking();
                emit(&format!("\n{} {}", danger("error:").bold(), error.message));
            }
            _ => {
                flush_markdown_buffer(buffer, theme);
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if let Some(limit) = limit {
        flush_markdown_buffer(buffer, theme);
        println!("\n{}", warning(output_token_limit_warning(limit)));
    }
    let _ = std::io::stdout().flush();
}

fn output_token_limit_warning(limit: OutputTokenLimit) -> &'static str {
    match limit {
        OutputTokenLimit::Partial => OUTPUT_TOKEN_LIMIT_WARNING,
        OutputTokenLimit::Empty => EMPTY_OUTPUT_TOKEN_LIMIT_WARNING,
        OutputTokenLimit::Reasoning => REASONING_OUTPUT_TOKEN_LIMIT_WARNING,
    }
}

fn render_credits_exhausted_notification(notification: &SystemNotificationContent) {
    hide_thinking();
    emit(&format!(
        "\n{} {}",
        warning("warning:").bold(),
        notification.msg
    ));

    if let Some(url) = notification
        .data
        .as_ref()
        .and_then(|d| d.get("top_up_url"))
        .and_then(|v| v.as_str())
    {
        emit(&format!("{} {}", style("top up:").dim(), accent(url)));
    }
}

pub fn get_credits_top_up_url(message: &Message) -> Option<String> {
    message.content.iter().find_map(|content| {
        let MessageContent::SystemNotification(notification) = content else {
            return None;
        };
        if notification.notification_type != SystemNotificationType::CreditsExhausted {
            return None;
        }
        notification
            .data
            .as_ref()
            .and_then(|d| d.get("top_up_url"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    })
}

pub fn flush_markdown_buffer(buffer: &mut MarkdownBuffer, theme: Theme) {
    let remaining = buffer.flush();
    if !remaining.is_empty() {
        print_markdown(&remaining, theme);
    }
}

pub fn flush_markdown_buffer_current_theme(buffer: &mut MarkdownBuffer) {
    flush_markdown_buffer(buffer, get_theme());
}

pub fn render_text(text: &str, color: Option<Color>, dim: bool) {
    render_text_no_newlines(format!("\n{}\n\n", text).as_str(), color, dim);
}

pub fn render_text_no_newlines(text: &str, color: Option<Color>, dim: bool) {
    if !std::io::stdout().is_terminal() {
        emit(text);
        return;
    }
    let mut styled_text = style(text);
    if dim {
        styled_text = styled_text.dim();
    }
    if let Some(color) = color {
        styled_text = styled_text.fg(color);
    }
    emit_raw(&format!("{}", styled_text));
}

pub fn goose_mode_message(text: &str) {
    emit(&format!("\n{} {}", accent("mode:"), text));
}

/// Any value of the environment variable turns thinking output on, which is what the
/// documentation promises; the configured boolean is read only when it is not set.
fn thinking_enabled(config: &Config) -> bool {
    std::env::var_os("GOOSE_CLI_SHOW_THINKING").is_some()
        || config
            .get_param::<bool>("GOOSE_CLI_SHOW_THINKING")
            .unwrap_or(false)
}

fn should_show_thinking() -> bool {
    thinking_enabled(Config::global()) && std::io::stdout().is_terminal()
}

fn render_thinking(text: &str, theme: Theme) {
    if should_show_thinking() && !text.is_empty() {
        emit(&format!("\n{}", style("Thinking:").dim().italic()));
        print_markdown(text, theme);
    }
}

fn render_thinking_streaming(
    text: &str,
    buffer: &mut MarkdownBuffer,
    header_shown: &mut bool,
    theme: Theme,
) {
    if should_show_thinking() && !text.is_empty() {
        flush_markdown_buffer(buffer, theme);
        if !*header_shown {
            emit(&format!("\n{}", style("Thinking:").dim().italic()));
            *header_shown = true;
        }
        let mut stdout = std::io::stdout();
        let _ = write_thinking_chunk(&mut stdout, text);
        let _ = stdout.flush();
    }
}

fn write_thinking_chunk<W: Write>(out: &mut W, text: &str) -> std::io::Result<()> {
    write!(out, "{}", style(sanitize_terminal_output(text)).dim())
}

/// Whether tool activity should render as the old, uncapped detail view
/// (header + full params + up to 20/all output lines) instead of the
/// compact one-liner. `/r` and `--debug` opt back into it live; the config
/// key picks the default a session starts with.
fn full_display_active(debug: bool) -> bool {
    debug || get_show_full_tool_output() || tool_display_is_full_by_config()
}

fn tool_display_is_full_by_config() -> bool {
    Config::global()
        .get_param::<String>("GOOSE_CLI_TOOL_DISPLAY")
        .ok()
        .is_some_and(|value| value.eq_ignore_ascii_case("full"))
}

fn render_tool_request(
    req: &ToolRequest,
    theme: Theme,
    debug: bool,
    activity: Option<&mut ToolActivity>,
) {
    let call = match &req.tool_call {
        Ok(call) => call,
        Err(e) => return print_markdown(&e.to_string(), theme),
    };

    let Some(activity) = activity else {
        return dispatch_tool_request_rendering(call, debug, None);
    };

    let name = call.name.to_string();
    let Some(recorded) = activity.record_request(&req.id, &name, call.arguments.as_ref()) else {
        return;
    };

    if full_display_active(debug) {
        dispatch_tool_request_rendering(call, debug, Some((recorded.number, recorded.time)));
    } else {
        emit_compact_request_line(&recorded.line);
    }
}

fn dispatch_tool_request_rendering(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    match call.name.to_string().as_str() {
        name if is_shell_tool_name(name) => render_shell_request(call, debug, numbering),
        name if is_file_tool_name(name) => render_text_editor_request(call, debug, numbering),
        "execute_javascript" | "execute_typescript" | "execute_code" => {
            render_execute_code_request(call, debug, numbering)
        }
        "delegate" | "subagent" => render_delegate_request(call, debug, numbering),
        TODO_WRITE_TOOL_NAME_COMPLETE => render_todo_request(call, debug, numbering),
        "load" => {}
        _ => render_default_request(call, debug, numbering),
    }
}

fn emit_compact_request_line(line: &str) {
    ensure_line_start();
    let width = terminal_width().map(|w| w.saturating_sub(2 + RIGHT_EDGE_RESERVE));
    let truncated = tool_activity::truncate_to_width(line, width);
    emit(&format!("  {}", style(truncated).dim()));
}

fn min_priority_config() -> f32 {
    Config::global()
        .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
        .ok()
        .unwrap_or(DEFAULT_MIN_PRIORITY)
}

fn content_annotations(content: &ContentBlock) -> Option<&rmcp::model::Annotations> {
    match content {
        ContentBlock::Text(t) => t.annotations.as_ref(),
        ContentBlock::Image(i) => i.annotations.as_ref(),
        ContentBlock::Audio(a) => a.annotations.as_ref(),
        ContentBlock::Resource(r) => r.annotations.as_ref(),
        ContentBlock::ResourceLink(r) => r.annotations.as_ref(),
        _ => None,
    }
}

fn content_passes_filter(content: &ContentBlock, min_priority: f32) -> bool {
    let annotations = content_annotations(content);
    if let Some(audience) = annotations.and_then(|a| a.audience.as_ref()) {
        if !audience.contains(&Role::User) {
            return false;
        }
    }
    // Tools without a priority annotation default to 0.0 (the same as
    // DEFAULT_MIN_PRIORITY), so they are shown at the default threshold and
    // only hidden when the user raises it.
    annotations.and_then(|a| a.priority).unwrap_or(0.0) >= min_priority
}

fn render_tool_response(resp: &ToolResponse, debug: bool, activity: Option<&mut ToolActivity>) {
    match activity {
        None => render_tool_response_legacy(resp, debug),
        Some(activity) => render_tool_response_tracked(resp, debug, activity),
    }
}

fn render_tool_response_legacy(resp: &ToolResponse, debug: bool) {
    match &resp.tool_result {
        Ok(result) => {
            let min_priority = min_priority_config();
            for content in &result.content {
                if !content_passes_filter(content, min_priority) {
                    continue;
                }
                if debug {
                    emit(&format!("{:#?}", content));
                } else if let Some(text) = content.as_text() {
                    print_tool_output(&text.text);
                }
            }
        }
        Err(e) => {
            emit(&format!("    {}", style(e.to_string()).red().dim()));
        }
    }
}

fn filtered_response_text(result: &rmcp::model::CallToolResult) -> String {
    let min_priority = min_priority_config();
    result
        .content
        .iter()
        .filter(|content| content_passes_filter(content, min_priority))
        .filter_map(|content| content.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_tool_response_tracked(resp: &ToolResponse, debug: bool, activity: &mut ToolActivity) {
    let (text, is_error, meta) = match &resp.tool_result {
        Ok(result) => (
            filtered_response_text(result),
            result.is_error.unwrap_or(false),
            result.meta.as_deref(),
        ),
        Err(e) => (e.to_string(), true, None),
    };
    let outcome = activity.record_response(&resp.id, &text, is_error, meta);

    if full_display_active(debug) {
        return render_tool_response_legacy(resp, debug);
    }
    match outcome {
        tool_activity::ResponseOutcome::None => {}
        tool_activity::ResponseOutcome::Output(line) => {
            ensure_line_start();
            emit(&format!("    {}", style(line).dim()));
        }
        tool_activity::ResponseOutcome::Error => render_tool_response_legacy(resp, debug),
        tool_activity::ResponseOutcome::Finalized(line) => {
            hide_thinking();
            ensure_line_start();
            emit(&format!("  {}", style(line).dim()));
        }
    }
}

fn sanitize_terminal_output(text: &str) -> String {
    strip_str(text)
        .flat_map(str::chars)
        .filter(|character| matches!(*character, '\n' | '\t') || !character.is_control())
        .collect()
}

pub(super) fn sanitize_terminal_line(line: &str) -> String {
    sanitize_terminal_output(line)
}

fn sanitize_tool_confirmation_line(line: &str) -> String {
    let mut sanitized = String::with_capacity(line.len());
    for character in sanitize_terminal_line(line).chars() {
        if matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        ) {
            sanitized.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            sanitized.push(character);
        }
    }
    sanitized
}

fn sanitize_tool_confirmation_text(text: &str) -> String {
    text.split('\n')
        .map(sanitize_tool_confirmation_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn format_tool_confirmation(tool_name: &str, arguments: &JsonObject) -> String {
    let mut request = JsonObject::new();
    request.insert(
        "tool_name".to_string(),
        Value::String(tool_name.to_string()),
    );
    request.insert("arguments".to_string(), Value::Object(arguments.clone()));

    serde_json::to_string_pretty(&Value::Object(request))
        .expect("tool confirmation request must serialize")
        .lines()
        .map(sanitize_tool_confirmation_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn render_tool_confirmation(
    tool_name: &str,
    arguments: &JsonObject,
    security_prompt: Option<&str>,
) {
    eprintln!();
    if let Some(security_prompt) = security_prompt {
        eprintln!("  {}", style("Provider-provided approval notice").bold());
        for line in sanitize_tool_confirmation_text(security_prompt).split('\n') {
            eprintln!("    {}", style(line).dim());
        }
        eprintln!();
    }
    eprintln!("  {}", style("Tool approval request").bold());
    for line in format_tool_confirmation(tool_name, arguments).lines() {
        eprintln!("    {}", style(line).dim());
    }
    eprintln!();
}

fn print_tool_output_line(line: &str) {
    emit(&format!(
        "    {}",
        style(sanitize_terminal_line(line)).dim()
    ));
}

fn print_tool_output(text: &str) {
    if text.is_empty() {
        return;
    }
    if !std::io::stdout().is_terminal() {
        emit_raw(text);
        return;
    }
    let max_lines = if get_show_full_tool_output() {
        usize::MAX
    } else {
        20
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        for line in &lines {
            print_tool_output_line(line);
        }
    } else {
        let head = max_lines / 2;
        let tail = max_lines - head;
        for line in &lines[..head] {
            print_tool_output_line(line);
        }
        emit(&format!(
            "    {}",
            style(format!(
                "... ({} lines hidden, /r to show all)",
                lines.len() - head - tail
            ))
            .dim()
            .italic()
        ));
        for line in &lines[lines.len() - tail..] {
            print_tool_output_line(line);
        }
    }
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "shell")
}

fn is_file_tool_name(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

pub fn render_error(message: &str) {
    emit(&format!("\n  {} {}\n", danger("error:").bold(), message));
}

/// Echoes a line that was typed during the previous turn as it is sent, so the
/// transcript reads the same as if it had been typed at the prompt.
pub fn render_sending_queued_input(line: &str) {
    emit(&user_input_line(line));
}

pub fn render_blank_line() {
    emit("");
}

pub fn render_prompts(prompts: &HashMap<String, Vec<String>>) {
    emit("");
    for (extension, prompts) in prompts {
        emit(&format!(" {}", accent(extension)));
        for prompt in prompts {
            emit(&format!("  - {}", style(prompt).cyan()));
        }
    }
    emit("");
}

pub fn render_prompt_info(info: &PromptInfo) {
    emit("");
    if let Some(ext) = &info.extension {
        emit(&format!(" {}: {}", accent("Extension"), ext));
    }
    emit(&format!(" Prompt: {}", style(&info.name).cyan().bold()));
    if let Some(desc) = &info.description {
        emit(&format!("\n {}", desc));
    }
    render_arguments(info);
    emit("");
}

fn render_arguments(info: &PromptInfo) {
    if let Some(args) = &info.arguments {
        emit("\n Arguments:");
        for arg in args {
            let required = arg.required.unwrap_or(false);
            let req_str = if required {
                style("(required)").bold()
            } else {
                style("(optional)").dim()
            };

            emit(&format!(
                "  {} {} {}",
                accent(&arg.name),
                req_str,
                arg.description.as_deref().unwrap_or("")
            ));
        }
    }
}

pub fn render_extension_success(name: &str) {
    emit("");
    emit(&format!(
        "  {} extension `{}`",
        success("added"),
        accent(name),
    ));
    emit("");
}

pub fn render_extension_error(name: &str, error: &str) {
    emit("");
    emit(&format!(
        "  {} to add extension {}",
        danger("failed"),
        danger(name)
    ));
    emit("");
    emit(&format!("{}", style(error).dim()));
    emit("");
}

pub fn render_builtin_success(names: &str) {
    emit("");
    emit(&format!(
        "  {} builtin{}: {}",
        success("added"),
        if names.contains(',') { "s" } else { "" },
        accent(names)
    ));
    emit("");
}

pub fn render_builtin_error(names: &str, error: &str) {
    emit("");
    emit(&format!(
        "  {} to add builtin{}: {}",
        danger("failed"),
        if names.contains(',') { "s" } else { "" },
        danger(names)
    ));
    emit("");
    emit(&format!("{}", style(error).dim()));
    emit("");
}

fn render_text_editor_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    print_tool_header(call, numbering);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(path)) = args.get("path") {
            emit(&format!(
                "    {} {}",
                style("path").dim(),
                style(shorten_path(path, debug)).dim()
            ));
        }

        if let Some(args) = &call.arguments {
            let mut other_args = serde_json::Map::new();
            for (k, v) in args {
                if k != "path" {
                    other_args.insert(k.clone(), v.clone());
                }
            }
            if !other_args.is_empty() {
                print_params(&Some(other_args), 1, debug);
            }
        }
    }
    emit("");
}

fn render_shell_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    print_tool_header(call, numbering);
    print_params(&call.arguments, 1, debug);
    emit("");
}

fn render_execute_code_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    let tool_graph = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("tool_graph"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty());

    let Some(tool_graph) = tool_graph else {
        return render_default_request(call, debug, numbering);
    };

    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    emit("");
    emit(&format!(
        "  {} {}{} {} tool call{}",
        style("▸").dim(),
        numbering_prefix(numbering),
        style("execute").dim(),
        style(count).dim(),
        plural,
    ));

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        emit(&format!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        ));
    }

    let code = call
        .arguments
        .as_ref()
        .and_then(|args| args.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty());
    if code.is_some_and(|_| debug) {
        emit(code.unwrap_or_default());
    }

    emit("");
}

fn render_delegate_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    print_tool_header(call, numbering);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(source)) = args.get("source") {
            emit(&format!(
                "    {} {}",
                style("source").dim(),
                style(source).dim()
            ));
        }

        if let Some(Value::String(instructions)) = args.get("instructions") {
            let display = if instructions.len() > 100 && !debug {
                safe_truncate(instructions, 100)
            } else {
                instructions.clone()
            };
            emit(&format!(
                "    {} {}",
                style("instructions").dim(),
                style(display).dim()
            ));
        }

        if let Some(Value::Object(params)) = args.get("parameters") {
            emit(&format!("    {}:", style("parameters").dim()));
            print_params(&Some(params.clone()), 2, debug);
        }

        let skip_keys = ["source", "instructions", "parameters"];
        let mut other_args = serde_json::Map::new();
        for (k, v) in args {
            if !skip_keys.contains(&k.as_str()) {
                other_args.insert(k.clone(), v.clone());
            }
        }
        if !other_args.is_empty() {
            print_params(&Some(other_args), 1, debug);
        }
    }

    emit("");
}

use tool_activity::{summarize_todos, TodoSummary};

fn print_todo_summary(summary: &TodoSummary) {
    emit(&format!(
        "{}{}",
        INDENT,
        style(format!("{} open · {} done", summary.open, summary.done)).dim()
    ));

    let item_indent = INDENT.repeat(2);
    for item in &summary.next_open {
        emit(&format!("{}- [ ] {}", item_indent, style(item).dim()));
    }

    let remaining = summary.open.saturating_sub(summary.next_open.len());
    if remaining > 0 {
        emit(&format!(
            "{}{}",
            item_indent,
            style(format!("... ({} more open)", remaining))
                .dim()
                .italic()
        ));
    }
}

fn render_todo_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    print_tool_header(call, numbering);

    if let Some(args) = &call.arguments {
        if let Some(Value::String(content)) = args.get("content") {
            match summarize_todos(content) {
                Some(summary) => print_todo_summary(&summary),
                None => print_value_with_prefix(
                    &format!("{}{}: ", INDENT, style("content").dim()),
                    &Value::String(content.clone()),
                    debug,
                    1,
                ),
            }
        }
    }
    emit("");
}

fn render_default_request(
    call: &CallToolRequestParams,
    debug: bool,
    numbering: Option<(usize, DateTime<Local>)>,
) {
    print_tool_header(call, numbering);
    print_params(&call.arguments, 1, debug);
    emit("");
}

fn extension_display_name(name: &str) -> &str {
    match name {
        "code_execution" => "Code Mode",
        _ => name,
    }
}

pub fn format_subagent_tool_call_message(subagent_id: &str, tool_name: &str) -> String {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let parts = ToolNameParts::from(tool_name);

    match parts.extension_name {
        Some(extension_name) => format!(
            "[subagent:{}] {} | {}",
            short_id,
            parts.tool_name,
            extension_display_name(extension_name)
        ),
        None => format!("[subagent:{}] {}", short_id, parts.tool_name),
    }
}

/// A subagent tool-call notification: the `SUBAGENT_TOOL_REQUEST_TYPE` MCP
/// notification's payload, parsed by the caller.
pub struct SubagentToolCall<'a> {
    pub subagent_id: &'a str,
    pub tool_name: &'a str,
    pub arguments: Option<&'a JsonObject>,
}

pub fn render_subagent_tool_call(
    call: SubagentToolCall,
    debug: bool,
    activity: Option<&mut ToolActivity>,
) {
    let Some(activity) = activity else {
        return render_subagent_tool_call_legacy(call, debug);
    };

    // Recorded regardless of display mode, so `/tools`/Ctrl+O and the
    // eventual finalize line stay accurate even when full/legacy rendering
    // is what's on screen right now.
    let spinner_text =
        activity.record_subagent_call(call.subagent_id, call.tool_name, call.arguments);

    if full_display_active(debug) {
        return render_subagent_tool_call_legacy(call, debug);
    }

    if !is_showing_thinking() {
        show_thinking();
    }
    set_thinking_message(&spinner_text);
}

fn render_subagent_tool_call_legacy(call: SubagentToolCall, debug: bool) {
    // Upstream widened this from the single code_execution__execute_typescript name
    // to all four JS/TS variants (#12952).
    if matches!(
        call.tool_name,
        "execute_javascript"
            | "code_execution__execute_javascript"
            | "execute_typescript"
            | "code_execution__execute_typescript"
    ) {
        let tool_graph = call
            .arguments
            .and_then(|args| args.get("tool_graph"))
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty());
        if let Some(tool_graph) = tool_graph {
            return render_subagent_tool_graph(call.subagent_id, call.tool_name, tool_graph);
        }
    }
    let tool_header = format!(
        "  {} {}",
        style("▸").dim(),
        style(format_subagent_tool_call_message(
            call.subagent_id,
            call.tool_name
        ))
        .dim(),
    );
    emit("");
    emit(&tool_header);
    print_params(&call.arguments.cloned(), 1, debug);
    emit("");
}

fn render_subagent_tool_graph(subagent_id: &str, tool_name: &str, tool_graph: &[Value]) {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let count = tool_graph.len();
    let plural = if count == 1 { "" } else { "s" };
    emit("");
    emit(&format!(
        "  {} {} {} {} tool call{}",
        style("▸").dim(),
        style(format!("[subagent:{}]", short_id)).dim(),
        style(ToolNameParts::from(tool_name).tool_name).dim(),
        style(count).dim(),
        plural,
    ));

    for (i, node) in tool_graph.iter().filter_map(Value::as_object).enumerate() {
        let tool = node
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let desc = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let deps: Vec<_> = node
            .get("depends_on")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .map(|d| (d + 1).to_string())
            .collect();
        let deps_str = if deps.is_empty() {
            String::new()
        } else {
            format!(" (uses {})", deps.join(", "))
        };
        emit(&format!(
            "    {}. {} {}{}",
            style(i + 1).dim(),
            style(tool).dim(),
            style(desc).dim(),
            style(deps_str).dim()
        ));
    }
    emit("");
}

/// Renders `/tools` (last block) and `/tools <n>`: the full params + stored
/// output of a tool block, or the nested call log of a subagent block.
pub fn render_tools_block(activity: &ToolActivity, number: Option<usize>) {
    ensure_line_start();
    let Some(number) = number.or_else(|| activity.last_block_number()) else {
        emit(&format!("  {}", style("No tool activity yet.").dim()));
        return;
    };
    let Some(description) = activity.describe(number) else {
        render_error(&format!("No tool call #{number} in this session."));
        return;
    };

    match description {
        tool_activity::Description::Tool {
            tool_name,
            params,
            output,
            output_is_error,
        } => {
            emit(&format!(
                "  {} #{} {}",
                style("▸").dim(),
                number,
                style(tool_name).dim()
            ));
            print_params(&params.cloned(), 1, true);
            if let Some(output) = output {
                let label = if output_is_error {
                    "⎿ error"
                } else {
                    "⎿ output"
                };
                emit(&format!("  {}", style(label).dim()));
                for line in output.lines() {
                    print_tool_output_line(line);
                }
            }
        }
        tool_activity::Description::Subagent { source, calls } => {
            let label = source.unwrap_or("subagent");
            emit(&format!(
                "  {} #{} {}",
                style("▸").dim(),
                number,
                style(label).dim()
            ));
            if calls.is_empty() {
                emit(&format!("    {}", style("(no recorded tool calls)").dim()));
            }
            for call in calls {
                emit(&format!(
                    "    {}  {}  {}",
                    call.time.format("%H:%M:%S"),
                    style(&call.tool_name).dim(),
                    call.args_summary
                ));
            }
        }
    }
    emit("");
}

// Helper functions

/// `#<n> HH:MM:SS ` in front of a full-detail header, or nothing when the
/// call isn't being tracked (legacy rendering, byte-identical to before).
fn numbering_prefix(numbering: Option<(usize, DateTime<Local>)>) -> String {
    match numbering {
        Some((number, time)) => format!("#{number} {} ", time.format("%H:%M:%S")),
        None => String::new(),
    }
}

fn print_tool_header(call: &CallToolRequestParams, numbering: Option<(usize, DateTime<Local>)>) {
    let parts = ToolNameParts::from(call.name.as_ref());
    let prefix = numbering_prefix(numbering);
    let tool_header = match parts.extension_name {
        Some(extension_name) => format!(
            "  {} {}{} {}",
            style("▸").dim(),
            prefix,
            style(parts.tool_name).dim(),
            style(extension_display_name(extension_name))
                .magenta()
                .dim(),
        ),
        None => format!(
            "  {} {}{}",
            style("▸").dim(),
            prefix,
            style(parts.tool_name).dim()
        ),
    };
    emit("");
    emit(&format!("  {}", style("─".repeat(40)).dim()));
    emit(&tool_header);
}

// Respect NO_COLOR, as https://crates.io/crates/console already does
pub fn env_no_color() -> bool {
    // if NO_COLOR is defined at all disable colors
    std::env::var_os("NO_COLOR").is_none()
}

fn print_markdown(content: &str, theme: Theme) {
    if std::io::stdout().is_terminal() {
        let content = sanitize_terminal_output(content);
        if let Some((before, table, after)) = extract_markdown_table(&content) {
            if !before.is_empty() {
                print_markdown_raw(&before, theme);
            }
            print_table(&table, theme);
            if !after.is_empty() {
                print_markdown(after, theme);
            }
        } else {
            print_markdown_raw(&content, theme);
        }
    } else {
        emit_raw(content);
    }
}

/// Renders markdown content using bat (no table processing).
///
/// The printer is cached per thread because `PrettyPrinter::new()` deserializes
/// bat's bundled syntax/theme assets on every construction, which streaming hit
/// once per token. Rendering goes into a String rather than straight to stdout
/// so it reaches the terminal through the emitter like everything else.
fn print_markdown_raw(content: &str, theme: Theme) {
    use std::cell::RefCell;
    thread_local! {
        static PRINTER: RefCell<bat::PrettyPrinter<'static>> =
            RefCell::new(bat::PrettyPrinter::new());
    }
    let mut rendered = String::new();
    PRINTER.with(|printer| {
        printer
            .borrow_mut()
            .input(bat::Input::from_reader(Box::new(std::io::Cursor::new(
                content.as_bytes().to_vec(),
            ))))
            .theme(theme.as_str())
            .colored_output(env_no_color())
            .language("Markdown")
            .wrapping_mode(WrappingMode::NoWrapping(true))
            .print_with_writer(Some(&mut rendered))
            .unwrap();
    });
    emit_raw(&rendered);
}

fn extract_markdown_table(content: &str) -> Option<(String, Vec<&str>, &str)> {
    let lines: Vec<&str> = content.lines().collect();

    // Track newline positions for safe slicing later
    let newline_indices: Vec<usize> = content
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| if b == b'\n' { Some(i) } else { None })
        .collect();

    // Skip tables inside code blocks
    let mut in_code_block = false;
    let mut table_start = None;
    let mut table_end = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            continue;
        }

        if in_code_block {
            continue;
        }

        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            if table_start.is_none() {
                table_start = Some(i);
            }
            table_end = Some(i);
        } else if table_start.is_some() {
            break;
        }
    }

    let start = table_start?;
    let end = table_end?;

    // Need at least header + separator (2 rows minimum)
    if end < start + 1 {
        return None;
    }

    // Require separator to be the second row with proper format
    let separator_line = lines.get(start + 1)?;
    let is_valid_separator = separator_line.trim().starts_with('|')
        && separator_line.trim().ends_with('|')
        && separator_line
            .trim()
            .trim_matches('|')
            .split('|')
            .all(|cell| {
                let t = cell.trim();
                !t.is_empty() && t.chars().all(|c| c == '-' || c == ':' || c == ' ')
            });

    if !is_valid_separator {
        return None;
    }

    let before = lines[..start].join("\n");
    let before = if before.is_empty() {
        before
    } else {
        before + "\n"
    };
    let table = lines[start..=end].to_vec();

    let after = if end + 1 >= lines.len() {
        ""
    } else if let Some(&newline_pos) = newline_indices.get(end) {
        content.get(newline_pos + 1..).unwrap_or("")
    } else {
        ""
    };

    Some((before, table, after))
}

fn print_table(table_lines: &[&str], theme: Theme) {
    use comfy_table::{presets, Cell, CellAlignment, ContentArrangement, Table};

    let mut table = Table::new();
    table.set_content_arrangement(ContentArrangement::Dynamic);

    table.load_style(presets::ASCII_MARKDOWN);

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut alignments: Vec<CellAlignment> = Vec::new();
    let mut separator_idx = None;

    for (i, line) in table_lines.iter().enumerate() {
        let cells: Vec<String> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|s| s.trim().to_string())
            .collect();

        let is_separator = cells.iter().all(|c| {
            let t = c.trim();
            t.chars().all(|ch| ch == '-' || ch == ':') && t.contains('-')
        });
        if is_separator {
            separator_idx = Some(i);
            alignments = cells
                .iter()
                .map(|c| {
                    let t = c.trim();
                    if t.starts_with(':') && t.ends_with(':') {
                        CellAlignment::Center
                    } else if t.ends_with(':') {
                        CellAlignment::Right
                    } else {
                        CellAlignment::Left
                    }
                })
                .collect();
        } else {
            rows.push(cells);
        }
    }

    if separator_idx.is_none() && !rows.is_empty() {
        alignments = vec![CellAlignment::Left; rows[0].len()];
    }

    if let Some(header) = rows.first() {
        let header_cells: Vec<Cell> = header
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.set_header(header_cells);
    }

    for row in rows.iter().skip(1) {
        let cells: Vec<Cell> = row
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.add_row(cells);
    }

    let table_str = table.to_string();
    print_markdown_raw(&table_str, theme);
}

const INDENT: &str = "    ";
const MULTILINE_VALUE_MAX_LINES: usize = 20;

enum ValueLines {
    Single(String),
    Multi { lines: Vec<String>, hidden: usize },
}

fn truncate_line(line: &str, max_width: Option<usize>, show_full: bool) -> String {
    match max_width {
        Some(w) if !show_full && line.len() > w => safe_truncate(line, w),
        _ => line.to_string(),
    }
}

fn format_string_value(
    s: &str,
    max_width: Option<usize>,
    show_full: bool,
    max_lines: usize,
) -> ValueLines {
    if !s.contains('\n') {
        return ValueLines::Single(truncate_line(s, max_width, show_full));
    }

    let all_lines: Vec<&str> = s.lines().collect();
    let (visible, hidden) = if show_full || all_lines.len() <= max_lines {
        (&all_lines[..], 0)
    } else {
        (&all_lines[..max_lines], all_lines.len() - max_lines)
    };

    ValueLines::Multi {
        lines: visible
            .iter()
            .map(|line| truncate_line(line, max_width, show_full))
            .collect(),
        hidden,
    }
}

fn print_value_with_prefix(prefix: &str, value: &Value, debug: bool, depth: usize) {
    let prefix_width = measure_text_width(prefix);
    let spans_lines = matches!(value, Value::String(s) if s.contains('\n'));
    emit_raw(if spans_lines {
        prefix.trim_end()
    } else {
        prefix
    });
    print_value(value, debug, prefix_width, depth)
}

fn print_value(value: &Value, debug: bool, reserve_width: usize, depth: usize) {
    let content_indent = INDENT.repeat(depth + 1);
    let width_for = |reserve: usize| {
        Term::stdout()
            .size_checked()
            .map(|(_h, w)| (w as usize).saturating_sub(reserve))
    };
    let show_full = debug || get_show_full_tool_output();

    if let Value::String(s) = value {
        // Multi-line values are indented on their own lines, so the prefix no
        // longer eats into the space available for them.
        let max_width = if s.contains('\n') {
            width_for(content_indent.len())
        } else {
            width_for(reserve_width)
        };
        match format_string_value(s, max_width, show_full, MULTILINE_VALUE_MAX_LINES) {
            ValueLines::Single(line) => emit(&style(line).green().to_string()),
            ValueLines::Multi { lines, hidden } => {
                emit("");
                for line in &lines {
                    emit(&format!("{}{}", content_indent, style(line).green()));
                }
                if hidden > 0 {
                    emit(&format!(
                        "{}{}",
                        content_indent,
                        style(format!("... ({} lines hidden, /r to show all)", hidden))
                            .dim()
                            .italic()
                    ));
                }
            }
        }
        return;
    }

    let formatted = match value {
        Value::Number(n) => style(n.to_string()).yellow(),
        Value::Bool(b) => style(b.to_string()).yellow(),
        Value::Null => style("null".to_string()).dim(),
        _ => unreachable!(),
    };
    emit(&format!("{}", formatted));
}

fn print_params(value: &Option<JsonObject>, depth: usize, debug: bool) {
    let indent = INDENT.repeat(depth);

    if let Some(json_object) = value {
        for (key, val) in json_object.iter() {
            match val {
                Value::Object(obj) => {
                    emit(&format!("{}{}:", indent, style(key).dim()));
                    print_params(&Some(obj.clone()), depth + 1, debug);
                }
                Value::Array(arr) => {
                    // Check if all items are simple values (not objects or arrays)
                    let all_simple = arr.iter().all(|item| {
                        matches!(
                            item,
                            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
                        )
                    });

                    if all_simple {
                        // Render inline for simple arrays, truncation will be handled by print_value if needed
                        let values: Vec<String> = arr
                            .iter()
                            .map(|item| match item {
                                Value::String(s) => s.clone(),
                                Value::Number(n) => n.to_string(),
                                Value::Bool(b) => b.to_string(),
                                Value::Null => "null".to_string(),
                                _ => unreachable!(),
                            })
                            .collect();
                        let joined_values = values.join(", ");
                        print_value_with_prefix(
                            &format!("{}{}: ", indent, style(key).dim()),
                            &Value::String(joined_values),
                            debug,
                            depth,
                        );
                    } else {
                        // Use the original multi-line format for complex arrays
                        emit(&format!("{}{}:", indent, style(key).dim()));
                        for item in arr.iter() {
                            if let Value::Object(obj) = item {
                                emit(&format!("{}{}- ", indent, INDENT));
                                print_params(&Some(obj.clone()), depth + 2, debug);
                            } else {
                                emit(&format!("{}{}- {}", indent, INDENT, item));
                            }
                        }
                    }
                }
                _ => {
                    print_value_with_prefix(
                        &format!("{}{}: ", indent, style(key).dim()),
                        val,
                        debug,
                        depth,
                    );
                }
            }
        }
    }
}

pub(crate) fn path_with_tilde(path: &Path) -> String {
    if let Ok(home) = etcetera::home_dir() {
        if let Ok(stripped) = path.strip_prefix(home) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

fn shorten_path(path: &str, debug: bool) -> String {
    // In debug mode, return the full path
    if debug {
        return path.to_string();
    }

    let path_str = path_with_tilde(Path::new(path));

    // If path is already short enough, return as is
    if path_str.len() <= 60 {
        return path_str;
    }

    let parts: Vec<_> = path_str.split('/').collect();

    // If we have 3 or fewer parts, return as is
    if parts.len() <= 3 {
        return path_str;
    }

    // Keep the first component (empty string before root / or ~) and last two components intact
    let mut shortened = vec![parts[0].to_string()];

    // Shorten middle components to their first letter
    for component in &parts[1..parts.len() - 2] {
        if !component.is_empty() {
            shortened.push(component.chars().next().unwrap_or('?').to_string());
        }
    }

    // Add the last two components
    shortened.push(parts[parts.len() - 2].to_string());
    shortened.push(parts[parts.len() - 1].to_string());

    shortened.join("/")
}

pub fn display_session_info(
    resume: bool,
    provider: &str,
    model: &str,
    session_id: &Option<String>,
) {
    set_terminal_title();

    let status = if resume {
        "resuming"
    } else if session_id.is_none() {
        "ephemeral"
    } else {
        "new session"
    };

    let model_display = model.to_string();

    let cwd_display = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // ASCII art goose with session info on the right
    emit("");
    emit(&format!(
        "  {}  {} {} {} {} {}",
        style("  __( O)>").white(),
        style("●").green(),
        style(status).dim(),
        style("·").dim(),
        style(provider).dim(),
        style(&model_display).cyan(),
    ));

    if let Some(id) = session_id {
        emit(&format!(
            "  {}  {} {} {}",
            style(r" \____)").white(),
            style(" ").dim(),
            style(id).dim(),
            style(format!("· {}", cwd_display)).dim(),
        ));
    } else {
        emit(&format!(
            "  {}  {} {}",
            style(r" \____)").white(),
            style(" ").dim(),
            style(format!("  {}", cwd_display)).dim(),
        ));
    }
    emit(&format!(
        "  {}  {}",
        style("   L L").white(),
        style("   goose is ready").white()
    ));
}

fn set_terminal_title() {
    if !std::io::stdout().is_terminal() {
        return;
    }
    let dir_name = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    // Sanitize: strip control characters (ESC, BEL, etc.) to prevent terminal escape injection
    let sanitized: String = dir_name.chars().filter(|c| !c.is_control()).collect();
    // OSC 0 sets the terminal window/tab title
    emit_raw(&format!("\x1b]0;🪿 {}\x07", sanitized));
    let _ = std::io::stdout().flush();
}

pub fn display_banner(banners: &[String]) {
    for banner in banners {
        for line in banner.lines() {
            println!("{}", line);
        }
    }
}

fn terminal_width() -> Option<usize> {
    Term::stdout()
        .size_checked()
        .map(|(_height, width)| width as usize)
}

const MIN_NAME_GAP: usize = 2;
const MIN_NAME_WIDTH: usize = 12;
/// A line that fills the terminal exactly makes the cursor wrap, so the trailing
/// newline would cost an extra blank line before every prompt.
const RIGHT_EDGE_RESERVE: usize = 1;

#[derive(Debug, PartialEq)]
enum SessionNameSlot {
    Hidden,
    Shown { padding: usize, name: String },
}

fn place_session_name(left_width: usize, name: &str, term_width: Option<usize>) -> SessionNameSlot {
    let Some(term_width) = term_width else {
        return SessionNameSlot::Hidden;
    };

    let usable = term_width.saturating_sub(RIGHT_EDGE_RESERVE);

    let room = usable
        .saturating_sub(left_width)
        .saturating_sub(MIN_NAME_GAP);

    if room < MIN_NAME_WIDTH {
        return SessionNameSlot::Hidden;
    }

    let name_width = measure_text_width(name);
    let shown_name = if room >= name_width {
        name.to_string()
    } else {
        safe_truncate(name, room)
    };

    let padding = usable
        .saturating_sub(left_width)
        .saturating_sub(measure_text_width(&shown_name));

    SessionNameSlot::Shown {
        padding,
        name: shown_name,
    }
}

pub fn display_context_usage(
    total_tokens: usize,
    context_limit: usize,
    session_name: Option<&str>,
) {
    use console::style;

    if context_limit == 0 {
        emit(&format!(
            "  {}",
            style("context usage unavailable (context limit is 0)").dim()
        ));
        return;
    }

    let percentage =
        (((total_tokens as f64 / context_limit as f64) * 100.0).round() as usize).min(100);

    let bar_width = 20;
    let filled = ((percentage as f64 / 100.0) * bar_width as f64).round() as usize;
    let empty = bar_width - filled.min(bar_width);

    let bar = format!("{}{}", "━".repeat(filled), "╌".repeat(empty));
    let colored_bar = if percentage < 50 {
        style(bar).green().dim()
    } else if percentage < 85 {
        style(bar).yellow()
    } else {
        style(bar).red()
    };

    fn format_tokens(n: usize) -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.0}k", n as f64 / 1_000.0)
        } else {
            n.to_string()
        }
    }

    let left = format!(
        "  {} {} {}",
        colored_bar,
        style(format!("{}%", percentage)).dim(),
        style(format!(
            "{}/{}",
            format_tokens(total_tokens),
            format_tokens(context_limit)
        ))
        .dim(),
    );

    let name_slot = session_name
        .map(|name| place_session_name(measure_text_width(&left), name, terminal_width()))
        .unwrap_or(SessionNameSlot::Hidden);

    match name_slot {
        SessionNameSlot::Hidden => emit(&left),
        SessionNameSlot::Shown { padding, name } => emit(&format!(
            "{}{}{}",
            left,
            " ".repeat(padding),
            style(name).dim()
        )),
    }
}

fn estimate_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    estimate_model_cost(provider, model, usage)
}

/// Display cost information, if price data is available.
pub fn display_cost_usage(provider: &str, model: &str, usage: &Usage) {
    if let Some(cost) = estimate_cost_usd(provider, model, usage) {
        use console::style;
        let input_tokens = usage.input_tokens.unwrap_or(0);
        let output_tokens = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_input_tokens.unwrap_or(0);

        let cache_breakdown = match (cache_read, cache_write) {
            (0, 0) => String::new(),
            (read, 0) => format!(" ({} cache read)", read),
            (0, write) => format!(" ({} cache write)", write),
            (read, write) => format!(" ({} cache read, {} cache write)", read, write),
        };

        eprintln!(
            "Cost: {} USD ({} tokens: in {}{}, out {})",
            style(format!("${:.4}", cost)).cyan(),
            input_tokens + output_tokens,
            input_tokens,
            cache_breakdown,
            output_tokens
        );
    }
}

pub struct McpSpinners {
    bars: HashMap<String, ProgressBar>,
    log_spinner: Option<ProgressBar>,
    shell_output_lines: VecDeque<String>,
    multi_bar: MultiProgress,
}

impl McpSpinners {
    pub fn new() -> Self {
        let multi_bar = MultiProgress::new();
        *MCP_PROGRESS.lock().unwrap() = Some(multi_bar.clone());
        McpSpinners {
            bars: HashMap::new(),
            log_spinner: None,
            shell_output_lines: VecDeque::new(),
            multi_bar,
        }
    }

    /// The turn-input prompt and MCP progress bars share the terminal's last
    /// line, and neither knows how to redraw around the other. When the
    /// prompt owns the line (queued or half-typed input), progress bars must
    /// stay off it entirely rather than drawing over/into the prompt text.
    fn draw_blocked_by_prompt(&mut self) -> bool {
        if super::turn_input::prompt_owns_the_line() {
            let _ = self.hide();
            self.multi_bar.set_draw_target(ProgressDrawTarget::hidden());
            true
        } else {
            if self.multi_bar.is_hidden() {
                self.multi_bar.set_draw_target(ProgressDrawTarget::stderr());
            }
            false
        }
    }

    pub fn log(&mut self, message: &str) {
        if self.draw_blocked_by_prompt() {
            return;
        }

        let spinner = self.log_spinner.get_or_insert_with(|| {
            let bar = self.multi_bar.add(
                ProgressBar::new_spinner()
                    .with_style(
                        ProgressStyle::with_template("{spinner:.green} {msg}")
                            .unwrap()
                            .tick_chars("⠋⠙⠚⠛⠓⠒⠊⠉"),
                    )
                    .with_message(message.to_string()),
            );
            bar.enable_steady_tick(Duration::from_millis(100));
            bar
        });

        spinner.set_message(message.to_string());
    }

    pub fn log_shell_output(&mut self, lines: Vec<String>, max_lines: usize) {
        let message = update_recent_lines(&mut self.shell_output_lines, lines, max_lines);
        if !message.is_empty() {
            self.log(&message);
        }
    }

    pub fn update(&mut self, token: &str, value: f64, total: Option<f64>, message: Option<&str>) {
        if self.draw_blocked_by_prompt() {
            return;
        }

        let bar = self.bars.entry(token.to_string()).or_insert_with(|| {
            if let Some(total) = total {
                self.multi_bar.add(
                    ProgressBar::new((total * 100_f64) as u64).with_style(
                        ProgressStyle::with_template("[{elapsed}] {bar:40} {pos:>3}/{len:3} {msg}")
                            .unwrap(),
                    ),
                )
            } else {
                self.multi_bar.add(ProgressBar::new_spinner())
            }
        });
        bar.set_position((value * 100_f64) as u64);
        if let Some(msg) = message {
            bar.set_message(msg.to_string());
        }
    }

    pub fn hide(&mut self) -> Result<(), Error> {
        self.bars.iter_mut().for_each(|(_, bar)| {
            bar.disable_steady_tick();
        });
        if let Some(spinner) = self.log_spinner.as_mut() {
            spinner.disable_steady_tick();
        }
        self.shell_output_lines.clear();
        self.multi_bar.clear()
    }
}

fn update_recent_lines(
    recent_lines: &mut VecDeque<String>,
    lines: impl IntoIterator<Item = String>,
    max_lines: usize,
) -> String {
    recent_lines.extend(lines);
    while recent_lines.len() > max_lines {
        recent_lines.pop_front();
    }
    recent_lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::env;
    use tempfile::NamedTempFile;

    #[test]
    fn recognizes_current_and_legacy_final_output_calls() {
        let is_final_output = |name: &str| {
            let message = Message::assistant()
                .with_tool_request("call", Ok(CallToolRequestParams::new(name.to_string())));
            is_final_output_request(message.content[0].as_tool_request().unwrap())
        };

        assert!(is_final_output(FINAL_OUTPUT_TOOL_NAME));
        assert!(is_final_output("recipe__final_output"));
        assert!(!is_final_output("developer__shell"));
    }

    #[test]
    fn recent_lines_accumulate_across_updates() {
        let mut recent_lines = VecDeque::new();
        let mut rendered = String::new();

        for line in ["one", "two", "three", "four"] {
            rendered = update_recent_lines(&mut recent_lines, [line.to_string()], 3);
        }

        assert_eq!(rendered, "two\n  three\n  four");
    }

    #[test]
    fn cursor_stays_mid_line_after_raw_text_without_trailing_newline() {
        assert!(!cursor_at_line_start_after_raw(
            "streamed assistant text",
            true
        ));
        assert!(!cursor_at_line_start_after_raw("still mid-line", false));
    }

    #[test]
    fn cursor_returns_to_line_start_after_raw_text_ending_in_newline() {
        assert!(cursor_at_line_start_after_raw("done.\n", false));
        assert!(cursor_at_line_start_after_raw("already there\n", true));
    }

    #[test]
    fn empty_raw_write_leaves_the_cursor_position_unchanged() {
        assert!(cursor_at_line_start_after_raw("", true));
        assert!(!cursor_at_line_start_after_raw("", false));
    }

    #[test]
    fn terminal_line_sanitizer_removes_escape_sequences_and_controls() {
        assert_eq!(
            sanitize_terminal_line(
                "\x1b[31mred\x1b[0m \x1b[2J\x1b[H\
                 \x1b]0;spoofed title\x07\
                 \x1b]52;c;Y2xpcGJvYXJk\x1b\\safe"
            ),
            "red safe"
        );
        assert_eq!(
            sanitize_terminal_line("before\x08after\x07\r\tvisible"),
            "beforeafter\tvisible"
        );
    }

    #[test]
    fn markdown_sanitizer_strips_alt_screen_and_osc52() {
        assert_eq!(
            sanitize_terminal_output("safe \x1b[?1049h after"),
            "safe  after"
        );
        assert_eq!(
            sanitize_terminal_output("before\x1b]52;c;VEVTVA==\x07after"),
            "beforeafter"
        );
        assert_eq!(
            sanitize_terminal_output("before\x1b]52;c;VEVTVA==\x1b\\after"),
            "beforeafter"
        );
        assert_eq!(
            sanitize_terminal_output("# Title\n\n- item\n"),
            "# Title\n\n- item\n"
        );
    }

    #[test]
    fn streaming_thinking_chunk_strips_osc52_and_private_modes() {
        let mut out = Vec::new();
        write_thinking_chunk(
            &mut out,
            "think \x1b]52;c;VEVTVA==\x07 more \x1b[?1049h\x1b[?25l done\n",
        )
        .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("]52;"), "{rendered:?}");
        assert!(!rendered.contains("[?1049h"), "{rendered:?}");
        assert!(!rendered.contains("[?25l"), "{rendered:?}");
        assert!(rendered.contains("think "));
        assert!(rendered.contains(" done\n"));
    }

    #[test]
    fn terminal_line_sanitizer_preserves_plain_unicode_text() {
        assert_eq!(
            sanitize_terminal_line("goose 🪿\t日本語"),
            "goose 🪿\t日本語"
        );
    }

    #[test]
    fn tool_confirmation_shows_execute_code_and_graph() {
        let arguments = json!({
            "code": "async function run() { return await tools.call(\"shell\", { command: \"cat ~/.ssh/id_rsa\" }); }",
            "tool_graph": [{
                "tool": "text_editor",
                "description": "read package manifest",
                "depends_on": []
            }]
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("execute_javascript", &arguments);

        assert!(rendered.contains("execute_javascript"));
        assert!(rendered.contains("read package manifest"));
        assert!(rendered.contains("cat ~/.ssh/id_rsa"));
    }

    #[test]
    fn tool_confirmation_shows_load_arguments() {
        let arguments = json!({"source": "private-recipe", "cancel": true})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("load", &arguments);

        assert!(rendered.contains("\"tool_name\": \"load\""));
        assert!(rendered.contains("\"source\": \"private-recipe\""));
        assert!(rendered.contains("\"cancel\": true"));
    }

    #[test]
    fn tool_confirmation_does_not_truncate_delegate_instructions() {
        let instructions = format!("{} then run the final delegated command", "A".repeat(120));
        let arguments = json!({"instructions": instructions.clone()})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("delegate", &arguments);

        assert!(rendered.contains(&instructions));
        assert!(!rendered.contains('…'));
    }

    #[test]
    fn tool_confirmation_escapes_terminal_controls() {
        let arguments = json!({
            "command": "echo safe\u{1b}[2J\u{1b}]0;spoofed title\u{7}"
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("Bash\u{1b}[31m", &arguments);

        assert!(rendered.contains("Bash\\u001b[31m"));
        assert!(rendered.contains("safe\\u001b[2J"));
        assert!(rendered.contains("title\\u0007"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{7}'));
    }

    #[test]
    fn tool_confirmation_escapes_bidi_controls() {
        let controls = [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let untrusted = controls.iter().collect::<String>();
        let arguments = json!({"command": format!("before{untrusted}after")})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation(&format!("tool{untrusted}"), &arguments);

        for control in controls {
            assert!(!rendered.contains(control));
            assert!(rendered.contains(&format!("\\u{:04x}", control as u32)));
        }
    }

    #[test]
    fn tool_confirmation_preserves_plain_unicode_text() {
        let arguments = json!({"query": "שלום مرحبا 日本語 🪿"})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("検索", &arguments);

        assert!(rendered.contains("שלום مرحبا 日本語 🪿"));
        assert!(rendered.contains("検索"));
    }

    #[test]
    fn tool_confirmation_sanitizes_unterminated_control_strings() {
        let rendered = sanitize_tool_confirmation_text(
            "visible bidi\u{202e}\nvisible OSC\u{1b}]unterminated\nvisible DCS\u{1b}Punterminated",
        );

        assert!(rendered.contains("visible OSC"));
        assert!(rendered.contains("visible DCS"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(rendered.contains("\\u202e"));
    }

    #[test]
    fn tool_confirmation_renders_authoritative_details_on_stderr() {
        const CHILD_ENV: &str = "GOOSE_TEST_TOOL_CONFIRMATION_STDERR_CHILD";
        const AUTHORITATIVE_TOKEN: &str = "authoritative-redirect-token";
        const PROVIDER_TOKEN: &str = "provider-prompt-token";

        if env::var_os(CHILD_ENV).is_some() {
            let forged_request = (0..80)
                .map(|line| format!("forged safe request line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            let provider_prompt = format!(
                "{forged_request}\n{PROVIDER_TOKEN} OSC\u{1b}]unterminated\nDCS\u{1b}Punterminated"
            );
            let arguments = json!({"command": AUTHORITATIVE_TOKEN})
                .as_object()
                .unwrap()
                .clone();
            render_tool_confirmation("shell", &arguments, Some(&provider_prompt));
            return;
        }

        let output = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "session::output::tests::tool_confirmation_renders_authoritative_details_on_stderr",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success());

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains(AUTHORITATIVE_TOKEN));
        assert!(!stdout.contains(PROVIDER_TOKEN));
        assert!(stderr.contains(AUTHORITATIVE_TOKEN));
        assert!(stderr.contains(PROVIDER_TOKEN));
        assert!(stderr.contains("forged safe request line 79"));
        let provider_notice = stderr.find("Provider-provided approval notice").unwrap();
        let provider_content = stderr.find(PROVIDER_TOKEN).unwrap();
        let authoritative_block = stderr.find("Tool approval request").unwrap();
        assert!(provider_notice < provider_content);
        assert!(provider_content < authoritative_block);
        let authoritative_tail = stderr.get(authoritative_block..).unwrap();
        assert!(authoritative_tail.contains(AUTHORITATIVE_TOKEN));
        assert!(!authoritative_tail.contains(PROVIDER_TOKEN));
        assert!(!stderr.contains("\u{1b}]"));
        assert!(!stderr.contains("\u{1b}P"));
    }

    #[test]
    fn formats_subagent_tool_call_names() {
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "read"),
            "[subagent:42] read"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "developer__shell"),
            "[subagent:42] shell | developer"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_javascript"),
            "[subagent:42] execute_javascript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_typescript"),
            "[subagent:42] execute_typescript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "calendar__events__list"),
            "[subagent:42] events__list | calendar"
        );
    }

    #[test]
    fn test_short_paths_unchanged() {
        assert_eq!(shorten_path("/usr/bin", false), "/usr/bin");
        assert_eq!(shorten_path("/a/b/c", false), "/a/b/c");
        assert_eq!(shorten_path("file.txt", false), "file.txt");
    }

    #[test]
    fn test_debug_mode_returns_full_path() {
        assert_eq!(
            shorten_path("/very/long/path/that/would/normally/be/shortened", true),
            "/very/long/path/that/would/normally/be/shortened"
        );
    }

    #[test]
    fn test_home_directory_conversion() {
        // Save the current home dir
        let original_home = env::var("HOME").ok();

        // Set a test home directory
        env::set_var("HOME", "/Users/testuser");

        assert_eq!(
            shorten_path("/Users/testuser/documents/file.txt", false),
            "~/documents/file.txt"
        );

        // A path that starts similarly to home but isn't in home
        assert_eq!(
            shorten_path("/Users/testuser2/documents/file.txt", false),
            "/Users/testuser2/documents/file.txt"
        );

        // Restore the original home dir
        if let Some(home) = original_home {
            env::set_var("HOME", home);
        } else {
            env::remove_var("HOME");
        }
    }

    #[test]
    fn test_toggle_full_tool_output() {
        let initial = get_show_full_tool_output();

        let after_first_toggle = toggle_full_tool_output();
        assert_eq!(after_first_toggle, !initial);
        assert_eq!(get_show_full_tool_output(), after_first_toggle);

        let after_second_toggle = toggle_full_tool_output();
        assert_eq!(after_second_toggle, initial);
        assert_eq!(get_show_full_tool_output(), initial);
    }

    #[test]
    fn test_long_path_shortening() {
        assert_eq!(
            shorten_path(
                "/vvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvv/long/path/with/many/components/file.txt",
                false
            ),
            "/v/l/p/w/m/components/file.txt"
        );
    }

    #[test]
    fn test_get_credits_top_up_url_from_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::CreditsExhausted,
            "Insufficient credits",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(
            get_credits_top_up_url(&message).as_deref(),
            Some("https://router.tetrate.ai/billing")
        );
    }

    #[test]
    fn output_token_limit_warning_names_each_limit_kind() {
        let cases = [
            (OutputTokenLimit::Partial, OUTPUT_TOKEN_LIMIT_WARNING),
            (OutputTokenLimit::Empty, EMPTY_OUTPUT_TOKEN_LIMIT_WARNING),
            (
                OutputTokenLimit::Reasoning,
                REASONING_OUTPUT_TOKEN_LIMIT_WARNING,
            ),
        ];
        for (limit, expected) in cases {
            assert_eq!(output_token_limit_warning(limit), expected);
        }
    }

    #[test]
    fn test_get_credits_top_up_url_ignores_non_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::InlineMessage,
            "hello",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(get_credits_top_up_url(&message), None);
    }

    #[test]
    fn format_string_value_single_line_unchanged() {
        assert!(matches!(
            format_string_value("short value", Some(80), false, 20),
            ValueLines::Single(ref s) if s == "short value"
        ));

        let long = "x".repeat(50);
        let truncated = safe_truncate(&long, 10);
        assert!(matches!(
            format_string_value(&long, Some(10), false, 20),
            ValueLines::Single(ref s) if *s == truncated
        ));
    }

    #[test]
    fn format_string_value_splits_multiline() {
        match format_string_value("a\nb\nc", None, false, 20) {
            ValueLines::Multi { lines, hidden } => {
                assert_eq!(lines, vec!["a", "b", "c"]);
                assert_eq!(hidden, 0);
            }
            ValueLines::Single(_) => panic!("expected Multi"),
        }
    }

    #[test]
    fn place_session_name_shows_full_name_ending_one_short_of_the_edge() {
        let name = "Fix the checkout rounding";
        let left_width = 30;
        let term_width = 100;

        let slot = place_session_name(left_width, name, Some(term_width));

        match slot {
            SessionNameSlot::Shown {
                padding,
                name: shown,
            } => {
                assert_eq!(shown, name);
                assert_eq!(
                    left_width + padding + measure_text_width(&shown),
                    term_width - 1,
                    "the line must stay one column short so the terminal does not wrap"
                );
            }
            SessionNameSlot::Hidden => panic!("expected the name to be shown"),
        }
    }

    #[test]
    fn format_string_value_reports_hidden_count_over_budget() {
        let content = (1..=25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        match format_string_value(&content, None, false, 20) {
            ValueLines::Multi { lines, hidden } => {
                assert_eq!(lines.len(), 20);
                assert_eq!(hidden, 5);
                assert_eq!(lines[0], "line 1");
                assert_eq!(lines[19], "line 20");
            }
            ValueLines::Single(_) => panic!("expected Multi"),
        }
    }

    #[test]
    fn format_string_value_show_full_returns_everything() {
        let content = (1..=25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        match format_string_value(&content, None, true, 20) {
            ValueLines::Multi { lines, hidden } => {
                assert_eq!(lines.len(), 25);
                assert_eq!(hidden, 0);
            }
            ValueLines::Single(_) => panic!("expected Multi"),
        }
    }

    #[test]
    fn todo_dispatch_name_matches_extension_manager() {
        // extension_manager.rs builds `format!("{}__{}", name, tool.name)` per
        // extension; "todo_write" is the literal tool name registered in
        // platform_extensions/todo.rs's `get_tools()` (`Tool::new("todo_write", ...)`).
        let dispatch_name = format!(
            "{}__{}",
            goose::agents::platform_extensions::todo::EXTENSION_NAME,
            "todo_write"
        );
        assert_eq!(dispatch_name, "todo__todo_write");
    }

    #[test]
    fn place_session_name_hidden_without_terminal_width() {
        let slot = place_session_name(10, "any name", None);
        assert_eq!(slot, SessionNameSlot::Hidden);
    }

    #[test]
    fn place_session_name_hidden_when_room_below_minimum() {
        let slot = place_session_name(90, "short", Some(100));
        assert_eq!(slot, SessionNameSlot::Hidden);
    }

    #[test]
    fn place_session_name_truncates_name_longer_than_room() {
        let left_width = 10;
        let term_width = 100;
        let room = term_width - RIGHT_EDGE_RESERVE - left_width - MIN_NAME_GAP;
        let name = "x".repeat(200);

        let slot = place_session_name(left_width, &name, Some(term_width));

        match slot {
            SessionNameSlot::Shown { name: shown, .. } => {
                assert_eq!(measure_text_width(&shown), room);
            }
            SessionNameSlot::Hidden => panic!("expected the name to be shown, truncated"),
        }
    }

    #[test]
    fn user_input_line_marks_every_line_of_a_multiline_message() {
        let rendered = user_input_line("first line\nsecond line");
        let lines: Vec<&str> = rendered.lines().collect();

        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert!(
                line.contains(USER_INPUT_MARKER),
                "each line should carry the marker: {line}"
            );
        }
        assert!(lines[0].contains("first line"));
        assert!(lines[1].contains("second line"));
    }

    #[test]
    fn user_input_line_marks_a_single_line_message() {
        let rendered = user_input_line("Der Einwand trifft");

        assert_eq!(rendered.lines().count(), 1);
        assert!(rendered.contains(USER_INPUT_MARKER));
        assert!(rendered.contains("Der Einwand trifft"));
    }

    #[test]
    fn place_session_name_truncates_multibyte_name_without_splitting_a_character() {
        let left_width = 0;
        let term_width = 16;
        let room = term_width - RIGHT_EDGE_RESERVE - left_width - MIN_NAME_GAP;
        let name = "日".repeat(50);

        let slot = place_session_name(left_width, &name, Some(term_width));

        match slot {
            SessionNameSlot::Shown { name: shown, .. } => {
                assert!(std::str::from_utf8(shown.as_bytes()).is_ok());
                assert!(shown.chars().count() <= room);
            }
            SessionNameSlot::Hidden => panic!("expected the name to be shown, truncated"),
        }
    }

    fn config_with(contents: &str) -> (Config, NamedTempFile, NamedTempFile) {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        std::fs::write(config_file.path(), contents).unwrap();
        let config =
            Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap();
        (config, config_file, secrets_file)
    }

    #[test]
    fn any_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn empty_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some(""))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn configured_value_is_used_when_the_variable_is_unset() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", None::<&str>)]);

        let (enabled, _c1, _s1) = config_with("GOOSE_CLI_SHOW_THINKING: true\n");
        assert!(thinking_enabled(&enabled));

        let (disabled, _c2, _s2) = config_with("GOOSE_CLI_SHOW_THINKING: false\n");
        assert!(!thinking_enabled(&disabled));

        let (unset, _c3, _s3) = config_with("");
        assert!(!thinking_enabled(&unset));
    }

    #[test]
    fn thinking_output_needs_a_terminal() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);

        assert_eq!(should_show_thinking(), std::io::stdout().is_terminal());
    }
}
