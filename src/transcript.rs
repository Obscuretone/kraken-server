use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

#[path = "transcript_markdown.rs"]
mod markdown;
#[cfg(feature = "desktop")]
pub use markdown::find_display_page;
pub use markdown::{
    CodeColor, CopyItem, Face, ImageSource, InlineImage, Rendered, TextStyle, popup_markdown, popup_terminal,
    popup_markdown_sections, render, render_page,
};

use std::sync::{Arc, OnceLock};

const VIEW_BYTES: usize = 48 * 1024;
const VIEW_ENTRIES: usize = 80;
const OUTPUT_PREVIEW_BYTES: usize = 2048;
const OUTPUT_PREVIEW_LINES: usize = 14;
pub const OUTPUT_LINK_PREFIX: &str = "kraken-output:";
pub const TOOL_GROUP_LINK_PREFIX: &str = "kraken-tool-group:";
pub const SUBAGENT_LINK_PREFIX: &str = "kraken-subagent:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Claude,
    Detail(&'static str),
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "You",
            Self::Assistant => "Codex",
            Self::Claude => "Claude",
            Self::Detail(label) => label,
        }
    }

    pub fn uses_markdown(self) -> bool {
        matches!(
            self,
            Self::User | Self::Assistant | Self::Claude | Self::Detail("Plan" | "Review")
        )
    }

    fn is_tool(self) -> bool {
        matches!(
            self,
            Self::Detail("Tool" | "Command" | "Command status" | "Result" | "Tool error" | "Changed files")
        )
    }

    fn starts_tool_call(self) -> bool {
        matches!(self, Self::Detail("Tool" | "Command" | "Changed files"))
    }
}

pub enum Update {
    Reply(Role, String, u64, Attribution),
    Attribute(Role, String, Attribution),
    Message(Role),
    Tool(Role, String),
    Subagents(Vec<String>),
    UserImages(Vec<PathBuf>),
}

#[derive(Clone, Debug, Default, Deserialize, Hash, PartialEq, Eq, Serialize)]
pub struct Attribution {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl Attribution {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        let token = |value: Option<&str>, limit| {
            value
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= limit
                        && value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_./:[]".contains(&c))
                })
                .map(str::to_owned)
        };
        Self {
            model: token(
                model.filter(|m| !matches!(*m, "<synthetic>" | "default")),
                128,
            ),
            effort: token(
                effort.filter(|e| {
                    matches!(
                        *e,
                        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
                    )
                }),
                16,
            ),
        }
    }

    pub fn from_metadata(value: &Value) -> Self {
        Self::new(
            value["model"].as_str(),
            value["reasoningEffort"]
                .as_str()
                .or_else(|| value["effort"].as_str()),
        )
    }

    /// Prefer the more specific source, filling omissions from the matching reply or turn.
    pub fn with_fallback(mut self, fallback: &Self) -> Self {
        if self.model.is_none() || fallback.model.is_none() || self.model == fallback.model {
            self.effort = self.effort.or_else(|| fallback.effort.clone());
        }
        self.model = self.model.or_else(|| fallback.model.clone());
        self
    }

    pub fn caption(&self, role: Role) -> Option<String> {
        let model = self.model.as_deref().map(|model| match role {
            Role::Claude => claude_model_name(model).unwrap_or_else(|| model.to_owned()),
            _ => model.to_owned(),
        });
        match (model, self.effort.as_deref()) {
            (Some(model), Some(effort)) => Some(format!("{model} · {effort}")),
            (Some(model), None) => Some(model),
            (None, Some(effort)) => Some(format!("{effort} effort")),
            (None, None) => None,
        }
    }
}

fn claude_model_name(model: &str) -> Option<String> {
    let (family, version) = model.strip_prefix("claude-")?.split_once('-')?;
    let family = match family {
        "opus" => "Opus",
        "sonnet" => "Sonnet",
        "haiku" => "Haiku",
        "fable" => "Fable",
        _ => return None,
    };
    let (major, minor) = version.split_once('-')?;
    if !(1..=2).contains(&major.len())
        || !(1..=2).contains(&minor.len())
        || !major
            .bytes()
            .chain(minor.bytes())
            .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{family} {major}.{minor}"))
}

#[derive(Clone)]
pub struct Entry {
    pub role: Role,
    pub text: Arc<String>,
    pub images: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub attribution: Attribution,
    saved_prompt: Option<SavedPrompt>,
    subagents: Vec<String>,
    item: Option<(String, u64)>,
    paged_markdown: Arc<OnceLock<markdown::PagedMarkdown>>,
    output_preview: Arc<OnceLock<OutputPreview>>,
    output_expanded: Cell<bool>,
    tool_call_id: Option<String>,
    tool_group: Option<usize>,
    tool_group_expanded: Cell<bool>,
}

struct OutputPreview {
    formatted: Option<String>,
    end: usize,
    shortened: bool,
    more_lines: OnceLock<usize>,
}

impl Entry {
    pub fn saved_prompt(&self) -> Option<&SavedPrompt> {
        self.saved_prompt.as_ref()
    }

    fn needs_paged_markdown(&self) -> bool {
        self.role != Role::User && self.role.uses_markdown() && self.text.len() > VIEW_BYTES
    }

    fn display_bytes(&self) -> usize {
        match self.role {
            Role::Detail("Result" | "Tool error") if !self.output_expanded.get() => {
                self.output_preview().end
            }
            _ => self.display_text().len(),
        }
    }

    fn display_text(&self) -> &str {
        if matches!(self.role, Role::Detail("Result" | "Tool error")) {
            self.output_preview().formatted.as_deref().unwrap_or(&self.text)
        } else {
            &self.text
        }
    }

    fn output_preview(&self) -> &OutputPreview {
        self.output_preview.get_or_init(|| {
            let formatted = markdown::pretty_json(&self.text);
            let text = formatted.as_deref().unwrap_or(&self.text).trim_end_matches(['\n', '\r']);
            let limit = text.floor_char_boundary(text.len().min(OUTPUT_PREVIEW_BYTES));
            let end = text[..limit]
                .match_indices('\n')
                .nth(OUTPUT_PREVIEW_LINES - 1)
                .map_or(limit, |(index, _)| index);
            let shortened = end < text.len();
            OutputPreview {
                formatted,
                end,
                shortened,
                more_lines: OnceLock::new(),
            }
        })
    }

    fn remaining_output_lines(&self) -> usize {
        let preview = self.output_preview();
        *preview.more_lines.get_or_init(|| {
            self.display_text()[preview.end..]
                .trim_end_matches(['\n', '\r'])
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
        })
    }

    pub(crate) fn text_with_image_names(&self) -> Cow<'_, str> {
        if self.images.is_empty() {
            return Cow::Borrowed(&self.text);
        }
        let names = self.images.iter()
            .filter_map(|image| image.file_name())
            .map(|name| name.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ");
        Cow::Owned(if self.text.is_empty() {
            format!("Attachments · {names}")
        } else {
            format!("{}\nAttachments · {names}", self.text)
        })
    }
}

#[derive(Clone, Default)]
pub struct Transcript {
    entries: VecDeque<Entry>,
    reply_open: bool,
}

#[derive(Clone, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    pub role: String,
    pub text: String,
    pub images: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PathBuf>,
    pub attribution: Attribution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_prompt: Option<SavedPrompt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
pub struct SavedPrompt {
    pub turn: String,
    pub text: String,
    pub attachments: Vec<PathBuf>,
}

#[derive(Clone, Copy, Default)]
struct DisplayPoint {
    entry: usize,
    offset: usize,
}

impl Transcript {
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter()
    }

    #[cfg(target_os = "macos")]
    pub fn follow_up_excerpt(&self) -> Option<String> {
        use crate::engine::FOLLOW_UP_CONTEXT_LIMIT;
        let mut messages = self.entries.iter().rev()
            .filter(|entry| !matches!(entry.role, Role::Detail(_)));
        let reply = messages.next()?;
        if !matches!(reply.role, Role::Assistant | Role::Claude) || reply.text.trim().is_empty() {
            return None;
        }
        let prompt = messages.find(|entry| entry.role == Role::User)?;
        // Give each message half the budget so a long reply cannot hide the request.
        let tail = |text: &str| text[text.ceil_char_boundary(text.len().saturating_sub(FOLLOW_UP_CONTEXT_LIMIT / 2 - 32))..].to_owned();
        Some(format!("User:\n{}\n\nAssistant:\n{}", tail(&prompt.text), tail(&reply.text)))
    }

    pub(crate) fn clear_saved_prompts(&mut self) {
        for entry in &mut self.entries {
            entry.saved_prompt = None;
        }
    }

    pub(crate) fn into_history_entries(self) -> Vec<HistoryEntry> {
        self.entries.into_iter().map(|entry| HistoryEntry {
            role: entry.role.label().into(),
            text: Arc::unwrap_or_clone(entry.text),
            images: entry.images,
            files: entry.files,
            attribution: entry.attribution,
            saved_prompt: entry.saved_prompt,
            subagents: entry.subagents,
            tool_call_id: entry.tool_call_id,
        }).collect()
    }

    pub(crate) fn from_history_entries(entries: Vec<HistoryEntry>) -> Self {
        let mut transcript = Self::default();
        for entry in entries {
            let role = match entry.role.as_str() {
                "You" => Role::User,
                "Codex" => Role::Assistant,
                "Claude" => Role::Claude,
                "Plan" => Role::Detail("Plan"),
                "Review" => Role::Detail("Review"),
                "Tool" => Role::Detail("Tool"),
                "Command" => Role::Detail("Command"),
                "Command status" => Role::Detail("Command status"),
                "Result" => Role::Detail("Result"),
                "Changed files" => Role::Detail("Changed files"),
                "Tool error" => Role::Detail("Tool error"),
                "Context" => Role::Detail("Context"),
                "Subagent" => Role::Detail("Subagent"),
                "Notice" => Role::Detail("Notice"),
                "Guard" => Role::Detail("Guard"),
                "Error" => Role::Detail("Error"),
                "Background task stopped" => Role::Detail("Background task stopped"),
                "Background task failed" => Role::Detail("Background task failed"),
                _ => Role::Detail("Detail"),
            };
            if role == Role::Detail("Subagent") {
                transcript.apply(Update::Subagents(entry.subagents), entry.text);
            } else if role == Role::User {
                let mut attachments = entry.images;
                attachments.extend(entry.files);
                transcript.push_saved_user_message(entry.text, attachments, entry.saved_prompt);
            } else if let Some(id) = entry.tool_call_id.filter(|_| role.is_tool()) {
                transcript.push_tool(role, entry.text, id);
            } else {
                transcript.push_entry(role, entry.text, entry.attribution, entry.images);
            }
        }
        transcript
    }

    fn display_pages(&self) -> Vec<DisplayPoint> {
        let mut pages = vec![DisplayPoint::default()];
        let mut bytes = 0;
        let mut rows = 0;
        for (entry, item) in self.entries.iter().enumerate() {
            let collapsed = item.tool_group.is_some_and(|group| !self.entries[group].tool_group_expanded.get());
            if collapsed && item.tool_group != Some(entry) {
                continue;
            }
            let markdown = self.paged_markdown(entry, item);
            let size = if collapsed { 0 } else { markdown.map_or_else(|| item.display_bytes(), |md| md.bytes()) };
            if rows > 0 && (rows == VIEW_ENTRIES || bytes + size > VIEW_BYTES) {
                pages.push(DisplayPoint { entry, offset: 0 });
                bytes = 0;
                rows = 0;
            }
            let mut offset = 0;
            if let Some(markdown) = markdown {
                for next in markdown.breaks() {
                    offset = next;
                    pages.push(DisplayPoint { entry, offset });
                }
            } else {
                while size - offset > VIEW_BYTES {
                    offset = page_end(item.display_text(), offset);
                    pages.push(DisplayPoint { entry, offset });
                }
            }
            bytes += size - offset;
            rows += 1;
        }
        pages
    }

    fn paged_markdown<'a>(&self, index: usize, entry: &'a Entry) -> Option<&'a markdown::PagedMarkdown> {
        let streaming = self.reply_open && index + 1 == self.entries.len();
        if !streaming && entry.needs_paged_markdown() {
            Some(entry.paged_markdown.get_or_init(|| markdown::PagedMarkdown::new(&entry.text)))
        } else {
            None
        }
    }

    /// Toggle a tool output and return the page containing its first line.
    pub fn toggle_output(&self, index: usize) -> Option<usize> {
        let entry = self.entries.get(index)?;
        if !matches!(entry.role, Role::Detail("Result" | "Tool error"))
            || !entry.output_preview().shortened
        {
            return None;
        }
        entry.output_expanded.set(!entry.output_expanded.get());
        Some(self.page_for_entry(index))
    }

    pub fn toggle_tool_group(&self, index: usize) -> Option<usize> {
        let entry = self.entries.get(index).filter(|entry| entry.tool_group == Some(index))?;
        entry.tool_group_expanded.set(!entry.tool_group_expanded.get());
        Some(self.page_for_entry(index))
    }

    #[cfg(feature = "desktop")]
    pub fn expand_tool_group(&self, index: usize) {
        if let Some(entry) = self.entries.get(index).filter(|entry| entry.tool_group == Some(index)) {
            entry.tool_group_expanded.set(true);
        }
    }

    fn page_for_entry(&self, index: usize) -> usize {
        let pages = self.display_pages();
        pages.partition_point(|point| {
            point.entry < index || (point.entry == index && point.offset == 0)
        }) - 1
    }

    pub fn retain_output_expansion_from(&self, previous: &Self) {
        let keyed = previous.entries.iter().filter_map(|entry| {
            let id = entry.tool_call_id.as_deref()?;
            Some(((id, entry.role.label()), entry))
        }).collect::<HashMap<_, _>>();
        for (received, prior) in self.entries.iter().zip(&previous.entries) {
            if received.tool_call_id.is_none() && prior.tool_call_id.is_none()
                && prior.role == received.role && prior.text == received.text
            {
                received.output_expanded.set(prior.output_expanded.get());
                if prior.tool_group == received.tool_group {
                    received.tool_group_expanded.set(prior.tool_group_expanded.get());
                }
            }
        }
        for received in &self.entries {
            let Some(id) = received.tool_call_id.as_deref() else { continue };
            let Some(prior) = keyed.get(&(id, received.role.label())) else { continue };
            if received.text == prior.text {
                received.output_expanded.set(prior.output_expanded.get());
                received.tool_group_expanded.set(prior.tool_group_expanded.get());
            }
        }
    }

    pub fn display_page_count(&self) -> usize {
        self.display_pages().len()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// A completed large reply is ready to replace its streamed text with Markdown.
    pub fn finish_reply(&mut self) -> bool {
        std::mem::take(&mut self.reply_open)
            && self.entries.back().is_some_and(Entry::needs_paged_markdown)
    }

    pub fn push(&mut self, role: Role, text: String) {
        self.push_attributed(role, text, Attribution::default());
    }

    pub fn push_attributed(&mut self, role: Role, text: String, attribution: Attribution) {
        self.push_entry(role, text, attribution, Vec::new());
    }

    pub fn push_with_images(&mut self, role: Role, text: String, images: Vec<PathBuf>) {
        self.push_entry(role, text, Attribution::default(), images);
    }

    pub(crate) fn push_saved_user_message(&mut self, text: String, images: Vec<PathBuf>, saved: Option<SavedPrompt>) {
        let before = self.entries.len();
        self.push_with_images(Role::User, text, images);
        if self.entries.len() > before {
            self.entries.back_mut().expect("saved user message").saved_prompt = saved;
        }
    }

    fn push_entry(&mut self, role: Role, text: String, attribution: Attribution, mut images: Vec<PathBuf>) {
        self.finish_reply();
        let files = if role == Role::User {
            images.iter().filter(|path| !crate::workspace_file::is_image_path(path)
                && crate::desktop_bridge::attachment::is_attachment_path(path)).cloned().collect()
        } else {
            Vec::new()
        };
        images.retain(|path| {
            path.is_absolute()
                && path.as_os_str().len() <= 4096
                && crate::workspace_file::is_image_path(path)
        });
        if text.is_empty() && images.is_empty() && files.is_empty() {
            return;
        }
        let tool_group = if role.starts_tool_call() {
            Some(self.entries.len())
        } else if role.is_tool() {
            Some(self.entries.back().and_then(|entry| entry.tool_group).unwrap_or(self.entries.len()))
        } else {
            None
        };
        let entry = Entry {
            role,
            text: Arc::new(text),
            images,
            files,
            attribution,
            saved_prompt: None,
            subagents: Vec::new(),
            item: None,
            paged_markdown: Arc::default(),
            output_preview: Arc::default(),
            output_expanded: Cell::new(false),
            tool_call_id: None,
            tool_group,
            tool_group_expanded: Cell::new(false),
        };
        self.entries.push_back(entry);
    }

    pub(crate) fn push_tool(&mut self, role: Role, text: String, id: String) {
        if text.is_empty() {
            return;
        }
        let group = if role.starts_tool_call() {
            None
        } else {
            self.entries.iter().rposition(|entry| {
                entry.role.starts_tool_call() && entry.tool_call_id.as_deref() == Some(id.as_str())
            })
        };
        self.push(role, text);
        let mut entry = self.entries.pop_back().expect("nonempty tool entry");
        entry.tool_call_id = Some(id);
        let Some(group) = group else {
            entry.tool_group = Some(self.entries.len());
            self.entries.push_back(entry);
            return;
        };
        entry.tool_group = Some(group);
        let mut position = group + 1;
        while self.entries.get(position).is_some_and(|entry| entry.tool_group == Some(group)) {
            position += 1;
        }
        // Parallel calls can finish out of order. Insert the result below its call.
        for later in self.entries.iter_mut().skip(position) {
            if let Some(group) = &mut later.tool_group
                && *group >= position
            {
                *group += 1;
            }
        }
        self.entries.insert(position, entry);
    }

    pub fn apply(&mut self, change: Update, text: String) {
        match change {
            Update::Message(role) => self.push(role, text),
            Update::Tool(role, id) => self.push_tool(role, text, id),
            Update::Subagents(subagents) if !text.is_empty() => {
                self.push(Role::Detail("Subagent"), text);
                self.entries.back_mut().expect("inserted subagent entry").subagents = subagents;
            }
            Update::Subagents(_) => {}
            Update::UserImages(images) => self.push_with_images(Role::User, text, images),
            Update::Reply(role, item, block, attribution) => {
                self.stream(role, item, block, attribution, text)
            }
            Update::Attribute(role, item, attribution) => {
                for entry in &mut self.entries {
                    if entry.role == role && entry.item.as_ref().is_some_and(|(id, _)| *id == item)
                    {
                        entry.attribution = attribution.clone();
                    }
                }
            }
        }
    }

    fn stream(
        &mut self,
        role: Role,
        item: String,
        block: u64,
        attribution: Attribution,
        text: String,
    ) {
        if text.is_empty() {
            return;
        }
        let item = (item, block);
        if let Some(last) = self.entries.back_mut().filter(|entry| {
            self.reply_open && entry.role == role && entry.item.as_ref() == Some(&item)
        }) {
            Arc::make_mut(&mut last.text).push_str(&text);
            last.attribution = attribution.with_fallback(&last.attribution);
        } else {
            self.push_attributed(role, text, attribution);
            self.entries.back_mut().expect("nonempty reply").item = Some(item);
            self.reply_open = true;
        }
    }

    pub fn plain_text(&self) -> String {
        let mut text = String::new();
        for entry in &self.entries {
            text.push_str(entry.role.label());
            text.push('\n');
            text.push_str(&entry.text_with_image_names());
            text.push_str("\n\n");
        }
        text
    }

}

fn page_end(text: &str, offset: usize) -> usize {
    let cut = text.floor_char_boundary(offset + VIEW_BYTES);
    text[offset..cut]
        .rfind('\n')
        .filter(|pos| *pos > VIEW_BYTES / 2)
        .map_or(cut, |pos| offset + pos + 1)
}

pub fn shell_command_text(command: &str) -> String {
    command.to_owned()
}

pub fn output_text(text: &str) -> Option<String> {
    let mut plain = if text.contains('\x1b') {
        crate::shell_codec::strip_ansi(text)
    } else {
        text.to_owned()
    };
    plain.retain(|ch| !ch.is_control() || matches!(ch, '\n' | '\t' | '\r'));
    (!plain.trim().is_empty()).then_some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginates_streamed_messages_and_tools_without_dropping_text() {
        let reply =
            |item: &str| Update::Reply(Role::Assistant, item.into(), 0, Attribution::default());
        let mut page = Transcript::default();
        page.push(Role::User, "Look at the output".into());
        page.apply(reply("reply-a"), "**par".into());
        page.apply(reply("reply-a"), "tial**".into());
        page.apply(
            Update::Message(Role::Detail("Command")),
            "Codex\n# literal tool text".into(),
        );
        page.apply(reply("reply-b"), "Next block".into());
        assert_eq!(page.entries().count(), 4);
        assert_eq!(page.entries().nth(1).unwrap().text.as_str(), "**partial**");
        assert_eq!(page.entries().nth(2).unwrap().role.label(), "Command");
        assert!(
            page.plain_text()
                .contains("Command\nCodex\n# literal tool text")
        );
        let suffix = "🦀".repeat(VIEW_BYTES / 2);
        page.apply(reply("reply-b"), suffix.clone());
        let tail = page.entries().last().unwrap();
        assert_eq!(page.entries().count(), 4);
        assert_eq!(tail.text.as_str(), format!("Next block{suffix}"));
        assert_eq!(page.display_page_count(), 4);
    }
}
