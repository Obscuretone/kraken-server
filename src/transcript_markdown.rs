use super::{Entry, OUTPUT_LINK_PREFIX, Role, SUBAGENT_LINK_PREFIX, TOOL_GROUP_LINK_PREFIX, Transcript};
use crate::shell_highlight::{self, ShellColor};
use crate::workspace_file::FileReference;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use two_face::re_exports::syntect::easy::ScopeRegionIterator;
use two_face::re_exports::syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

const DISPLAY_LIMIT: usize = 96 * 1024;
const IMAGE_SLOT: &str = "\u{fffc}";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeColor {
    Keyword,
    String,
    Constant,
    Comment,
    Name,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Face {
    Caption,
    Normal,
    User,
    Assistant,
    Detail,
    Heading(u8),
    InlineCode,
    CodeBlock,
    CodeToken(CodeColor),
    Quote,
    /// A tool's name in a compact tool row.
    ToolName,
    /// A tool's argument (a path, a pattern, a URL) after its name.
    ToolDetail,
    /// A shell prompt line, like `$ cargo test`, in a terminal block.
    TerminalPrompt,
    /// Command or tool output in a terminal block.
    Terminal,
    Shell(ShellColor),
    /// The title of a notice that needs attention, like an injection-guard stop.
    AlertTitle,
    /// The body of that notice.
    Alert,
    /// A system message from Kraken: a refusal or a problem to act on.
    Notice,
    /// The user's own message, drawn as a bubble on the right.
    UserBubble,
    UserImage,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextStyle {
    pub face: Face,
    pub strong: bool,
    pub emphasis: bool,
    pub struck: bool,
}

impl TextStyle {
    fn face(face: Face) -> Self {
        Self {
            face,
            strong: false,
            emphasis: false,
            struck: false,
        }
    }
}

pub struct Span {
    pub offset: usize,
    pub length: usize,
    pub style: TextStyle,
    pub link: Option<usize>,
}

pub struct CopyItem {
    pub offset: usize,
    pub label: &'static str,
    pub text: Arc<String>,
    display_end: usize,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum ImageSource {
    Workspace(String),
    Attachment(PathBuf),
}

pub struct InlineImage {
    pub offset: usize,
    pub source: ImageSource,
}

pub struct Rendered {
    pub text: String,
    pub spans: Vec<Span>,
    pub links: Vec<String>,
    pub copies: Vec<CopyItem>,
    pub images: Vec<InlineImage>,
    length: usize,
    limit: usize,
}

impl Rendered {
    #[cfg(feature = "desktop")]
    pub fn append_page(&mut self, mut page: Self) -> usize {
        self.paragraph_break();
        let start = self.length;
        let links = self.links.len();
        for span in &mut page.spans {
            span.offset += start;
            span.link = span.link.map(|index| index + links);
        }
        for copy in &mut page.copies {
            copy.offset += start;
            copy.display_end += start;
        }
        for image in &mut page.images {
            image.offset += start;
        }
        self.text.push_str(&page.text);
        self.spans.append(&mut page.spans);
        self.links.append(&mut page.links);
        self.copies.append(&mut page.copies);
        self.images.append(&mut page.images);
        self.length += page.length;
        start
    }
}

/// A completed long message is parsed once so links, code fences and reference
/// definitions retain their meaning across page boundaries.
pub(super) struct PagedMarkdown {
    body: Rendered,
    plain: Arc<String>,
    // Byte and UTF-16 offsets for each page start.
    pages: Vec<(usize, usize)>,
}

impl PagedMarkdown {
    pub(super) fn new(source: &str) -> Self {
        let mut body = Rendered::new(usize::MAX);
        let plain = if let Some(json) = pretty_json(source) {
            highlight_code(&json, "json", &mut body);
            source.to_owned()
        } else {
            markdown(source, &mut body, LinkPolicy::Transcript);
            if body.text.is_empty() {
                body.plain(source, Face::Normal);
            }
            body.message_copy_text(0, 0)
        };
        // The page renderer supplies spacing after each fragment. Don't open
        // a page containing only Markdown's synthetic paragraph separator.
        let end = body.text.trim_end_matches('\n').len();
        if end > 0 {
            body.length -= body.text.len() - end;
            body.text.truncate(end);
        }
        let mut pages = vec![(0, 0)];
        let (mut offset, mut units) = (0, 0);
        while body.text.len() - offset > super::VIEW_BYTES {
            let end = super::page_end(&body.text, offset);
            units += body.text[offset..end].encode_utf16().count();
            offset = end;
            pages.push((offset, units));
        }
        Self { body, plain: Arc::new(plain), pages }
    }

    pub(super) fn bytes(&self) -> usize {
        self.body.text.len()
    }

    pub(super) fn breaks(&self) -> impl Iterator<Item = usize> + '_ {
        self.pages.iter().skip(1).map(|(offset, _)| *offset)
    }

    fn utf16_offset(&self, byte: usize) -> usize {
        if byte == self.bytes() {
            self.body.length
        } else {
            let page = self.pages.binary_search_by_key(&byte, |(offset, _)| *offset)
                .expect("Markdown slice is at a display page boundary");
            self.pages[page].1
        }
    }

    fn append(&self, output: &mut Rendered, from: usize, to: usize, header: usize) {
        let start = self.utf16_offset(from);
        let end = self.utf16_offset(to);
        let base = output.length;
        output.text.push_str(&self.body.text[from..to]);
        output.length += end - start;
        output.copy_entry(header, "Copy message", &self.plain);

        let first = self.body.spans.partition_point(|span| span.offset + span.length <= start);
        let mut links = HashMap::new();
        for span in self.body.spans[first..].iter().take_while(|span| span.offset < end) {
            let span_start = span.offset.max(start);
            let span_end = (span.offset + span.length).min(end);
            let link = span.link.map(|original| *links.entry(original).or_insert_with(|| {
                let index = output.links.len();
                output.links.push(self.body.links[original].clone());
                index
            }));
            output.spans.push(Span {
                offset: base + span_start - start,
                length: span_end - span_start,
                style: span.style,
                link,
            });
        }
        let first = self.body.images.partition_point(|image| image.offset < start);
        for image in self.body.images[first..].iter().take_while(|image| image.offset < end) {
            output.images.push(InlineImage {
                offset: base + image.offset - start,
                source: image.source.clone(),
            });
        }
        let first = self.body.copies.partition_point(|copy| copy.display_end <= start);
        for copy in self.body.copies[first..].iter().take_while(|copy| copy.offset < end) {
            output.copy_entry(base + copy.offset.max(start) - start, copy.label, &copy.text);
        }
    }
}

impl Rendered {
    fn new(limit: usize) -> Self {
        Self { text: String::new(), spans: Vec::new(), links: Vec::new(), copies: Vec::new(), images: Vec::new(), length: 0, limit }
    }
    fn push(&mut self, text: &str, style: TextStyle, link: Option<usize>) {
        let remaining = self.limit.saturating_sub(self.text.len());
        let text = &text[..text.floor_char_boundary(text.len().min(remaining))];
        if text.is_empty() {
            return;
        }
        let length = text.encode_utf16().count();
        if let Some(last) = self
            .spans
            .last_mut()
            .filter(|last| last.style == style && last.link == link)
        {
            last.length += length;
        } else {
            self.spans.push(Span {
                offset: self.length,
                length,
                style,
                link,
            });
        }
        self.text.push_str(text);
        self.length += length;
    }

    fn plain(&mut self, text: &str, face: Face) {
        self.push(text, TextStyle::face(face), None);
    }

    fn copy(&mut self, offset: usize, label: &'static str, text: &str) {
        if offset < self.length && !text.is_empty() {
            self.copies.push(CopyItem {
                offset,
                label,
                text: Arc::new(text.to_owned()),
                display_end: self.length,
            });
        }
    }

    fn copy_entry(&mut self, offset: usize, label: &'static str, text: &Arc<String>) {
        if offset < self.length && !text.is_empty() {
            self.copies.push(CopyItem {
                offset,
                label,
                text: Arc::clone(text),
                display_end: self.length,
            });
        }
    }

    fn message_copy_text(&self, byte: usize, mut offset: usize) -> String {
        let body = &self.text[byte..];
        let first = self.images.partition_point(|image| image.offset < offset);
        if first == self.images.len() {
            return body.trim_end_matches('\n').to_owned();
        }
        let mut images = self.images[first..].iter().peekable();
        let mut plain = String::new();
        let mut from = 0;
        for (index, ch) in body.char_indices() {
            if images.peek().is_some_and(|image| image.offset == offset) {
                plain.push_str(&body[from..index]);
                from = index + IMAGE_SLOT.len() + 1;
                images.next();
            }
            offset += ch.len_utf16();
        }
        plain.push_str(&body[from..]);
        plain.truncate(plain.trim_end_matches('\n').len());
        plain
    }

    fn image_slot(&mut self, source: ImageSource, face: Face) -> bool {
        self.line_break();
        if self.limit - self.text.len() < IMAGE_SLOT.len() + 1 {
            return false;
        }
        let offset = self.length;
        self.plain(IMAGE_SLOT, face);
        self.plain("\n", face);
        self.images.push(InlineImage { offset, source });
        true
    }

    fn image(&mut self, source: Option<ImageSource>, caption: &str, link: Option<&str>) {
        let user_image = matches!(&source, Some(ImageSource::Attachment(_)));
        let caption_face = if user_image { Face::UserImage } else { Face::Detail };
        let image_face = if user_image { Face::UserImage } else { Face::Normal };
        self.line_break();
        if !source.is_some_and(|source| self.image_slot(source, image_face)) {
            self.plain("Image · ", caption_face);
        }
        let link = link.map(|link| {
            let index = self.links.len();
            self.links.push(link.to_owned());
            index
        });
        self.push(caption, TextStyle::face(caption_face), link);
        self.plain("\n", caption_face);
    }

    fn line_break(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.plain("\n", Face::Normal);
        }
    }

    fn paragraph_break(&mut self) {
        self.line_break();
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.plain("\n", Face::Normal);
        }
    }
}

pub fn render(transcript: &Transcript) -> Rendered {
    render_page(transcript, 0)
}

pub fn render_page(transcript: &Transcript, page: usize) -> Rendered {
    let pages = transcript.display_pages();
    render_display_page(transcript, page, &pages)
}

#[cfg(feature = "desktop")]
pub fn find_display_page(transcript: &Transcript, mut matches: impl FnMut(&str) -> bool) -> Option<(usize, Option<usize>)> {
    let pages = transcript.display_pages();
    if let Some(page) = (0..pages.len()).rev().find(|&page| matches(&render_display_page(transcript, page, &pages).text)) {
        return Some((page, None));
    }
    for (index, entry) in transcript.entries.iter().enumerate().rev() {
        let Some(group) = entry.tool_group else { continue };
        let expanded = &transcript.entries[group].tool_group_expanded;
        if expanded.get() {
            continue;
        }
        let mut row = Rendered::new(usize::MAX);
        tool_entry(index, entry, entry.display_text(), true, &mut row);
        if !matches(&row.text) && !(entry.role == Role::Detail("Tool") && matches(entry.display_text())) {
            continue;
        }
        expanded.set(true);
        let pages = transcript.display_pages();
        let page = (0..pages.len()).rev().find(|&page| matches(&render_display_page(transcript, page, &pages).text));
        expanded.set(false);
        if let Some(page) = page {
            return Some((page, Some(group)));
        }
    }
    None
}

fn render_display_page(transcript: &Transcript, page: usize, pages: &[super::DisplayPoint]) -> Rendered {
    let mut output = Rendered::new(usize::MAX);
    let page = page.min(pages.len() - 1);
    let start = pages[page];
    let end = pages.get(page + 1).copied().unwrap_or(super::DisplayPoint {
        entry: transcript.entries.len(),
        offset: 0,
    });
    let mut previous_tool = false;
    for (index, entry) in transcript.entries.iter().enumerate().skip(start.entry) {
        if index > end.entry || (index == end.entry && end.offset == 0) {
            break;
        }
        let from = if index == start.entry { start.offset } else { 0 };
        if let Some(group) = entry.tool_group {
            let expanded = transcript.entries[group].tool_group_expanded.get();
            let heading = group == index && from == 0;
            if !expanded && !heading {
                continue;
            }
            if !previous_tool {
                output.paragraph_break();
            }
            if heading {
                tool_group_control(transcript, group, expanded, &mut output);
                output.line_break();
            }
            if expanded {
                let size = entry.display_text().len();
                let to = if index == end.entry { end.offset } else { size };
                tool_entry(index, entry, &entry.display_text()[from..to], from == 0, &mut output);
                if to < size {
                    output.line_break();
                    output.plain("Tool details continue on the next page", Face::ToolDetail);
                }
                output.line_break();
            }
            previous_tool = true;
            continue;
        }
        let cached = transcript.paged_markdown(index, entry);
        let size = cached.map_or_else(|| entry.display_text().len(), PagedMarkdown::bytes);
        let to = if index == end.entry { end.offset } else { size };
        let text = cached.map_or_else(|| &entry.display_text()[from..to], |md| &md.body.text[from..to]);
        let split = from > 0 || to < size;
        if previous_tool {
            output.paragraph_break();
            previous_tool = false;
        }
        // Guard stops, failures and system notices are drawn as cards so
        // they can't be missed.
        let card = match entry.role {
            Role::Detail("Guard") => Some("⚠︎  Injection guard stopped this turn"),
            Role::Detail("Error") => Some("⚠︎  The turn stopped with an error"),
            _ => None,
        };
        if let Some(title) = card {
            output.paragraph_break();
            let offset = output.length;
            output.plain(title, Face::AlertTitle);
            output.plain("\n", Face::AlertTitle);
            output.plain(text.trim_end(), Face::Alert);
            output.copy_entry(offset, "Copy alert", &entry.text);
            output.paragraph_break();
            continue;
        }
        if matches!(entry.role, Role::User) {
            // The user's messages sit on the right like a chat, as typed.
            output.paragraph_break();
            let offset = output.length;
            if let Some((title, label, target, body)) =
                crate::handoff::split_handoff(text.trim_end())
            {
                output.plain(title, Face::UserBubble);
                output.plain("\n\n", Face::UserBubble);
                let index = output.links.len();
                output.links.push(target.to_owned());
                output.push(label, TextStyle::face(Face::UserBubble), Some(index));
                output.plain("\n", Face::UserBubble);
                output.plain(body, Face::UserBubble);
            } else if !split && let Some(json) = pretty_json(text) {
                output.plain(&json, Face::UserBubble);
            } else {
                output.plain(if split { text } else { text.trim_end() }, Face::UserBubble);
            }
            if to == entry.text.len() {
                for image in &entry.images {
                    let name = image.file_name().unwrap_or_default().to_string_lossy();
                    output.image(Some(ImageSource::Attachment(image.clone())), &name, None);
                }
                for file in &entry.files {
                    let name = file.file_name().unwrap_or_default().to_string_lossy();
                    let index = output.links.len();
                    // A private composer attachment is opened through the active owner.
                    output.links.push(format!("kraken:attachment:{}", file.display()));
                    output.plain("\n", Face::UserBubble);
                    output.push(&format!("Save {name}…"), TextStyle::face(Face::UserBubble), Some(index));
                }
            }
            if entry.images.is_empty() {
                output.copy_entry(offset, "Copy message", &entry.text);
            } else {
                output.copy(offset, "Copy message", &entry.text_with_image_names());
            }
            output.paragraph_break();
            continue;
        }
        if matches!(entry.role, Role::Detail("Notice")) {
            output.paragraph_break();
            let offset = output.length;
            output.plain("ⓘ  ", Face::Notice);
            output.plain(text.trim_end(), Face::Notice);
            output.copy_entry(offset, "Copy notice", &entry.text);
            output.paragraph_break();
            continue;
        }
        let face = match entry.role {
            Role::User => Face::User,
            Role::Assistant | Role::Claude => Face::Assistant,
            Role::Detail(_) => Face::Detail,
        };
        let offset = output.length;
        output.plain(entry.role.label(), face);
        if matches!(entry.role, Role::Assistant | Role::Claude)
            && let Some(caption) = entry.attribution.caption(entry.role)
        {
            output.plain("  ", Face::Caption);
            output.plain(&caption, Face::Caption);
        }
        output.plain("\n", Face::Normal);
        if let Some(cached) = cached {
            cached.append(&mut output, from, to, offset);
        } else if entry.role.uses_markdown() && !split {
            if let Some(json) = pretty_json(text) {
                highlight_code(&json, "json", &mut output);
                output.copy_entry(offset, "Copy message", &entry.text);
            } else {
                let start = output.text.len();
                let start_utf16 = output.length;
                markdown(text, &mut output, LinkPolicy::Transcript);
                let plain = output.message_copy_text(start, start_utf16);
                output.copy(offset, "Copy message", &plain);
            }
        } else {
            output.plain(text, Face::Normal);
            if to == entry.text.len() && !entry.subagents.is_empty() {
                output.line_break();
                for (index, thread) in entry.subagents.iter().enumerate() {
                    if index > 0 {
                        output.plain(" · ", Face::Normal);
                    }
                    let label = if entry.subagents.len() == 1 {
                        "Open subagent".to_owned()
                    } else {
                        let suffix = thread.ceil_char_boundary(thread.len().saturating_sub(8));
                        format!("Open subagent {}", &thread[suffix..])
                    };
                    let link = output.links.len();
                    output.links.push(format!("{SUBAGENT_LINK_PREFIX}{thread}"));
                    output.push(&label, TextStyle::face(Face::Normal), Some(link));
                }
            }
            output.copy_entry(offset, "Copy message", &entry.text);
        }
        output.paragraph_break();
    }
    output.copies.sort_by_key(|item| item.offset);
    output
}

fn tool_group_control(transcript: &Transcript, group: usize, expanded: bool, output: &mut Rendered) {
    let entry = &transcript.entries[group];
    let is_tool_call = entry.role == Role::Detail("Tool");
    let headline = entry.text.lines().next().unwrap_or_default().trim();
    let (label, name, state) = match entry.role {
        Role::Detail("Tool") => {
            let (name, state) = headline.rsplit_once(" · ")
                .filter(|(_, state)| matches!(*state, "completed" | "failed" | "outcome unknown"))
                .unwrap_or((headline, ""));
            ("", if name.is_empty() { "Tool call" } else { name }, state)
        }
        Role::Detail("Command") => ("Command · ", headline, ""),
        Role::Detail("Changed files") => ("Changed files · ", headline, ""),
        _ => ("", "Tool output", ""),
    };
    let failed = state == "failed" || transcript.entries.iter().skip(group)
        .take_while(|entry| entry.tool_group == Some(group))
        .any(|entry| matches!(entry.role, Role::Detail("Tool error" | "Command status")));
    let state = match state {
        "outcome unknown" => " · outcome unknown",
        "failed" if expanded => " · failed",
        _ if failed => " · error",
        "completed" if expanded => " · completed",
        _ => "",
    };
    let preview: String = if expanded && is_tool_call {
        name.into()
    } else {
        name.chars().take(96).collect()
    };
    let ellipsis = if preview.len() < name.len() { "…" } else { "" };
    let disclosure = if expanded { "▾" } else { "▸" };
    let link = output.links.len();
    output.links.push(format!("{TOOL_GROUP_LINK_PREFIX}{group}"));
    let offset = output.length;
    output.push(&format!("{disclosure} {label}{preview}{ellipsis}{state}"), TextStyle::face(Face::ToolName), Some(link));
    if expanded && is_tool_call {
        output.copy_entry(offset, "Copy tool call", &entry.text);
    }
}

/// Renders the arguments and output below the tool disclosure.
fn tool_entry(index: usize, entry: &Entry, text: &str, first: bool, output: &mut Rendered) {
    let offset = output.length;
    let label = match entry.role {
        Role::Detail("Tool") if first => {
            if let Some((_, body)) = text.split_once('\n') {
                output.plain(body.trim_start_matches(['\r', '\n']), Face::Terminal);
            }
            return;
        }
        Role::Detail("Tool") => {
            output.plain(text, Face::Terminal);
            "Copy tool call"
        }
        Role::Detail("Command") => {
            shell_command(text, output);
            "Copy command"
        }
        Role::Detail("Result" | "Tool error") => {
            let expanded = entry.output_expanded.get();
            if expanded {
                output_control(index, "Show less", output);
                output.line_break();
            }
            if first && entry.role == Role::Detail("Tool error") {
                output.plain("Error: ", Face::Terminal);
            }
            if expanded {
                output.plain(text, Face::Terminal);
            } else {
                let preview = entry.output_preview();
                output.plain(text[..preview.end].trim_end_matches('\r'), Face::Terminal);
                if preview.shortened {
                    output.line_break();
                    let label = match entry.remaining_output_lines() {
                        0 => "Show full output".to_owned(),
                        1 => "Show 1 more line".to_owned(),
                        count => format!("Show {count} more lines"),
                    };
                    output_control(index, &label, output);
                }
            }
            "Copy output"
        }
        Role::Detail("Command status") => {
            output.plain(&format!("[{text}]"), Face::Terminal);
            "Copy status"
        }
        _ => {
            output.plain("⏺ Edited", Face::ToolName);
            for path in text.lines() {
                output.plain("\n   ", Face::ToolDetail);
                output.plain(path, Face::ToolDetail);
            }
            "Copy paths"
        }
    };
    output.copy_entry(offset, label, &entry.text);
}

fn shell_command(command: &str, output: &mut Rendered) {
    let mut prompt = Some("$ ");
    shell_highlight::highlight(command.trim_end_matches('\n'), |text, color| {
        for piece in text.split_inclusive('\n') {
            if let Some(prompt) = prompt.take() {
                output.plain(prompt, Face::TerminalPrompt);
            }
            output.plain(piece, color.map_or(Face::Terminal, Face::Shell));
            if piece.ends_with('\n') {
                prompt = Some("> ");
            }
        }
    });
}

fn highlight_command(command: &str, output: &mut Rendered) {
    shell_highlight::highlight(command, |text, color| {
        output.plain(text, color.map_or(Face::Terminal, Face::Shell));
    });
}

pub fn popup_terminal(details: &str, command: Option<&str>) -> Rendered {
    let mut output = Rendered::new(usize::MAX);
    if let Some(command) = command {
        output.plain(details, Face::Normal);
        output.paragraph_break();
        highlight_command(command, &mut output);
    } else {
        output.plain(details, Face::Terminal);
    }
    output
}

fn output_control(index: usize, label: &str, output: &mut Rendered) {
    let link = output.links.len();
    output.links.push(format!("{OUTPUT_LINK_PREFIX}{index}"));
    output.push(label, TextStyle::face(Face::ToolDetail), Some(link));
}

struct Format {
    face: Face,
    quotes: usize,
    strong: usize,
    emphasis: usize,
    strike: usize,
    lists: Vec<Option<u64>>,
    link: Option<usize>,
    table_header: bool,
    table_cell: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkPolicy {
    Transcript,
    WebOnly,
    LabelsOnly,
}

impl LinkPolicy {
    fn allows(self, target: &str) -> bool {
        self != Self::LabelsOnly
            && (safe_web_link(target)
                || (self == Self::Transcript && FileReference::parse(target).is_some()))
    }
}

/// Standalone views have no workspace delegate or image loader. They keep
/// image captions and can allow validated web links where appropriate.
pub fn popup_markdown(source: &str, web_links: bool) -> Rendered {
    let mut output = Rendered::new(DISPLAY_LIMIT);
    let end = source.floor_char_boundary(source.len().min(DISPLAY_LIMIT));
    let policy = if web_links { LinkPolicy::WebOnly } else { LinkPolicy::LabelsOnly };
    markdown(&source[..end], &mut output, policy);
    output
}

/// Display literal labels alongside Markdown descriptions with inert links.
pub fn popup_markdown_sections<'a>(
    sections: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Rendered {
    let mut output = Rendered::new(DISPLAY_LIMIT);
    for (label, source) in sections {
        output.paragraph_break();
        output.plain(label, Face::Normal);
        output.line_break();
        let remaining = DISPLAY_LIMIT - output.text.len();
        if remaining == 0 {
            break;
        }
        let end = source.floor_char_boundary(source.len().min(remaining));
        markdown(&source[..end], &mut output, LinkPolicy::LabelsOnly);
    }
    output
}

impl Format {
    fn new() -> Self {
        Self {
            face: Face::Normal,
            quotes: 0,
            strong: 0,
            emphasis: 0,
            strike: 0,
            lists: Vec::new(),
            link: None,
            table_header: false,
            table_cell: 0,
        }
    }

    fn style(&self) -> TextStyle {
        TextStyle {
            face: if self.face == Face::Normal && self.quotes > 0 {
                Face::Quote
            } else {
                self.face
            },
            strong: self.strong > 0 || self.table_header,
            emphasis: self.emphasis > 0,
            struck: self.strike > 0,
        }
    }

    fn open(&mut self, tag: Tag<'_>, output: &mut Rendered, links: LinkPolicy) {
        match tag {
            Tag::Heading { level, .. } => {
                output.line_break();
                self.face = Face::Heading(level as u8);
            }
            Tag::BlockQuote(_) => {
                output.line_break();
                self.quotes += 1;
            }
            Tag::List(start) => {
                output.line_break();
                self.lists.push(start);
            }
            Tag::Item => {
                output.line_break();
                let indent = "  ".repeat(self.lists.len().saturating_sub(1).min(8));
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{indent}{number}. ");
                        *number = number.saturating_add(1);
                        marker
                    }
                    _ => format!("{indent}• "),
                };
                output.push(&marker, self.style(), None);
            }
            Tag::Strong => self.strong += 1,
            Tag::Emphasis => self.emphasis += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } if links.allows(&dest_url) => {
                self.link = Some(output.links.len());
                output.links.push(dest_url.into_string());
            }
            Tag::TableHead => {
                self.table_header = true;
                self.table_cell = 0;
            }
            Tag::TableRow => self.table_cell = 0,
            Tag::TableCell => {
                if self.table_cell != 0 {
                    output.plain("  │  ", Face::Detail);
                }
                self.table_cell += 1;
            }
            _ => {}
        }
    }

    fn close(&mut self, end: TagEnd, output: &mut Rendered) {
        match end {
            TagEnd::Heading(_) => {
                self.face = Face::Normal;
                output.paragraph_break();
            }
            TagEnd::Paragraph if self.lists.is_empty() => output.paragraph_break(),
            TagEnd::Paragraph | TagEnd::Item | TagEnd::TableRow => output.line_break(),
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    output.paragraph_break();
                }
            }
            TagEnd::BlockQuote(_) => {
                self.quotes = self.quotes.saturating_sub(1);
                output.paragraph_break();
            }
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => self.link = None,
            TagEnd::TableHead => {
                self.table_header = false;
                output.line_break();
            }
            TagEnd::Table => output.paragraph_break(),
            _ => {}
        }
    }
}

fn markdown(source: &str, output: &mut Rendered, links: LinkPolicy) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut format = Format::new();
    let mut events = Parser::new_ext(source, options).into_offset_iter().peekable();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(tag @ Tag::Link { .. }) => {
                let Tag::Link { dest_url, .. } = &tag else { unreachable!() };
                if links == LinkPolicy::Transcript
                    && source[..range.start].rsplit('\n').next().unwrap_or_default().trim().is_empty()
                    && source[range.end..].split('\n').next().unwrap_or_default().trim().is_empty()
                    && !matches!(events.peek(), Some((Event::Start(Tag::Image { .. }), _)))
                    && FileReference::parse(dest_url)
                        .is_some_and(|file| file.line.is_none() && crate::workspace_file::is_image_path(&file.path))
                {
                    output.image_slot(ImageSource::Workspace(dest_url.to_string()), Face::Normal);
                }
                format.open(tag, output, links);
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                let mut alt = String::new();
                let mut depth = 1;
                for (event, _) in events.by_ref() {
                    match event {
                        Event::Start(Tag::Image { .. }) => depth += 1,
                        Event::End(TagEnd::Image) => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        Event::Text(text) | Event::Code(text) => alt.push_str(&text),
                        Event::SoftBreak | Event::HardBreak => alt.push(' '),
                        _ => {}
                    }
                }
                let target = dest_url.as_ref();
                let local = links == LinkPolicy::Transcript
                    && FileReference::parse(target)
                        .is_some_and(|file| crate::workspace_file::is_image_path(&file.path));
                let web = links != LinkPolicy::LabelsOnly && safe_web_link(target);
                let caption = if alt.trim().is_empty() { "Image" } else { alt.trim() };
                output.image(
                    local.then(|| ImageSource::Workspace(target.to_owned())),
                    caption,
                    (local || web).then_some(target),
                );
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                code_block(kind, &mut events.by_ref().map(|(event, _)| event), output);
            }
            Event::Start(tag) => format.open(tag, output, links),
            Event::End(tag) => format.close(tag, output),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                output.push(&text, format.style(), format.link);
            }
            Event::Code(code) => output.push(&code, TextStyle::face(Face::InlineCode), format.link),
            Event::SoftBreak => output.push(" ", format.style(), format.link),
            Event::HardBreak => output.push("\n", format.style(), format.link),
            Event::TaskListMarker(done) => {
                output.push(if done { "☑ " } else { "☐ " }, format.style(), None)
            }
            Event::Rule => {
                output.plain("────────", Face::Detail);
                output.paragraph_break();
            }
            _ => {}
        }
        if output.text.len() >= output.limit {
            break;
        }
    }
}

fn code_block<'a>(kind: CodeBlockKind<'_>, events: &mut impl Iterator<Item = Event<'a>>, output: &mut Rendered) {
    output.line_break();
    let offset = output.length;
    let available = output.limit - output.text.len();
    let mut code = String::new();
    for event in events {
        match event {
            Event::Text(text) => {
                let end = text.floor_char_boundary(text.len().min(available - code.len()));
                code.push_str(&text[..end]);
                if code.len() == available {
                    break;
                }
            }
            Event::End(TagEnd::CodeBlock) => break,
            _ => {}
        }
    }
    let language = match &kind {
        CodeBlockKind::Fenced(info) => info.split_whitespace().next(),
        CodeBlockKind::Indented => None,
    };
    if code.len() < available
        && language.is_none_or(|lang| lang.eq_ignore_ascii_case("json"))
        && let Some(mut json) = pretty_json(&code)
        && json.len() + 1 < available
    {
        json.push('\n');
        highlight_code(&json, "json", output);
    } else if let Some(language) = language {
        highlight_code(&code, language, output);
    } else {
        output.plain(&code, Face::CodeBlock);
    }
    if output.text.len() < output.limit {
        output.copy(offset, "Copy code", &code);
        output.paragraph_break();
    }
}

pub(super) fn pretty_json(source: &str) -> Option<String> {
    // shortcut: skip very large JSON on the UI thread; move formatting off-thread before raising the limit.
    if source.len() > DISPLAY_LIMIT {
        return None;
    }
    let source = source.trim_matches([' ', '\t', '\r', '\n']);
    if !matches!((source.as_bytes().first(), source.as_bytes().last()),
        (Some(b'{'), Some(b'}')) | (Some(b'['), Some(b']')))
    {
        return None;
    }
    // Validate without collecting a map or converting numbers. Only change
    // whitespace so duplicate keys, ordering, escapes and precision survive.
    serde_json::from_str::<serde::de::IgnoredAny>(source).ok()?;
    let mut pretty = String::with_capacity(source.len());
    let mut depth = 0;
    let mut previous = '\0';
    let mut in_string = false;
    let mut escaped = false;
    for ch in source.chars() {
        if in_string {
            pretty.push(ch);
            if ch == '"' && !escaped {
                in_string = false;
            }
            escaped = ch == '\\' && !escaped;
        } else if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
            let closing = matches!(ch, '}' | ']');
            if closing {
                depth -= 1;
            }
            let after_open = matches!(previous, '{' | '[');
            let empty_container = after_open && closing;
            if !empty_container && (previous == ',' || after_open || closing) {
                pretty.push('\n');
                pretty.extend(std::iter::repeat_n(' ', depth * 2));
            }
            pretty.push(ch);
            match ch {
                '{' | '[' => depth += 1,
                ':' => pretty.push(' '),
                '"' => in_string = true,
                _ => {}
            }
            previous = ch;
        }
        if pretty.len() > DISPLAY_LIMIT {
            return None;
        }
    }
    Some(pretty)
}

fn highlight_code(code: &str, language: &str, output: &mut Rendered) {
    static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
    static COLORS: LazyLock<[(Scope, CodeColor); 6]> = LazyLock::new(|| {
        use CodeColor::*;
        [
            ("keyword", Keyword),
            ("storage", Keyword),
            ("string", String),
            ("constant", Constant),
            ("comment", Comment),
            ("entity.name", Name),
        ]
        .map(|(name, color)| (Scope::new(name).expect("fixed syntax scope"), color))
    });
    let lowercase = language.to_ascii_lowercase();
    let language = match lowercase.as_str() {
        "shell" | "zsh" => "sh",
        other => other,
    };
    let Some(syntax) = SYNTAXES.find_syntax_by_token(language) else {
        output.plain(code, Face::CodeBlock);
        return;
    };
    let mut parser = ParseState::new(syntax);
    let mut scopes = ScopeStack::new();
    let mut offset = 0;
    // shortcut: for unusually large fences or lines, only color the bounded prefix;
    // move syntax parsing off the UI thread before raising these limits.
    'lines: for line in code.split_inclusive('\n') {
        if offset + line.len() > DISPLAY_LIMIT || line.len() > 16 * 1024 {
            break;
        }
        let Ok(ops) = parser.parse_line(line, &SYNTAXES) else {
            break;
        };
        for (part, op) in ScopeRegionIterator::new(&ops, line) {
            if scopes.apply(op).is_err() {
                break 'lines;
            }
            if part.is_empty() {
                continue;
            }
            let color = scopes.as_slice().iter().rev().find_map(|scope| {
                COLORS
                    .iter()
                    .find_map(|(prefix, color)| prefix.is_prefix_of(*scope).then_some(*color))
            });
            output.plain(part, color.map_or(Face::CodeBlock, Face::CodeToken));
            offset += part.len();
        }
    }
    output.plain(&code[offset..], Face::CodeBlock);
}

fn safe_web_link(target: &str) -> bool {
    target.len() <= 2048
        && (target.starts_with("https://") || target.starts_with("http://"))
        && !target
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_languages_color_code_and_preserve_copy_text() {
        for (language, code, token) in [
            ("RuSt linenos", "// 🦀\nfn main() {}\n", "fn"),
            ("py", "def greet():\n    return '🦀'\n", "def"),
            ("js", "const value = '🦀';\n", "const"),
            ("ts", "interface Greeting { message: string; }\n", "interface"),
            ("json", "{\n  \"valid\": true\n}\n", "true"),
            ("bash", "if true; then echo '🦀'; fi\n", "if"),
        ] {
            let mut chat = Transcript::default();
            chat.push(Role::Assistant, format!("🦀\n\n```{language}\n{code}```"));
            let output = render(&chat);
            let byte = output.text.rfind(code).unwrap() + code.find(token).unwrap();
            let offset = output.text[..byte].encode_utf16().count();
            assert!(output.spans.iter().any(|span| {
                matches!(span.style.face, Face::CodeToken(_))
                    && span.offset <= offset
                    && span.offset + span.length >= offset + token.len()
            }), "{language} did not highlight {token}");
            let copy = output.copies.iter().find(|item| item.label == "Copy code").unwrap();
            assert_eq!(copy.text.as_str(), code);
        }

        for source in ["```\nfn main() {}\n```", "```unknown\nfn main() {}\n```", "    fn main() {}\n"] {
            let mut output = Rendered::new(usize::MAX);
            markdown(source, &mut output, LinkPolicy::Transcript);
            assert!(output.spans.iter().all(|span| !matches!(span.style.face, Face::CodeToken(_))));
            assert_eq!(output.copies[0].text.as_str(), "fn main() {}\n");
        }
    }

    #[test]
    fn streaming_highlights_an_open_fence() {
        let mut chat = Transcript::default();
        chat.apply(
            super::super::Update::Reply(
                Role::Claude, "reply".into(), 0, super::super::Attribution::default(),
            ),
            "```rust\nlet greeting = \"hello\";\n".into(),
        );
        let output = render(&chat);
        assert!(output.spans.iter().any(|span| span.style.face == Face::CodeToken(CodeColor::String)));
        assert_eq!(output.copies[1].text.as_str(), "let greeting = \"hello\";\n");
    }

    #[test]
    fn long_messages_are_pageable_and_copy_the_entire_message() {
        let mut chat = Transcript::default();
        chat.push(Role::User, "The first saved question".into());
        let reply = format!("Opening marker\n{}\nTail marker", "middle 🦀 ".repeat(17000));
        chat.push(Role::Assistant, reply.clone());
        chat.push(Role::User, "The newest saved question".into());
        let pages: Vec<_> = (0..chat.display_page_count()).map(|page| render_page(&chat, page)).collect();
        assert!(pages.len() >= 4);
        assert!(pages.first().unwrap().text.contains("The first saved question"));
        assert!(pages[1].text.contains("Opening marker"));
        assert!(pages.last().unwrap().text.contains("Tail marker"));
        assert!(pages.last().unwrap().text.contains("The newest saved question"));
        let rendered_crabs: usize = pages.iter().map(|page| page.text.matches('🦀').count()).sum();
        assert_eq!(rendered_crabs, 17000);
        assert!(pages.iter().skip(1).all(|page| page.text.len() < 50 * 1024));
        let mut complete = Rendered::new(usize::MAX);
        markdown(&reply, &mut complete, LinkPolicy::Transcript);
        let full = complete.message_copy_text(0, 0);
        assert!(pages[1].copies.iter().any(|item| item.text.as_str() == full));
    }

    #[test]
    fn paged_markdown_preserves_styles_links_attachments_and_complete_clipboard_text() {
        let code = "  echo '🦀'\n".repeat(4500);
        let emphasized = "🦀 ".repeat(11000);
        let reply = format!(
            "[Opening][docs]\n\n**{emphasized}end bold**\n\n```sh\n{code}```\n\n![Preview](preview.png)\n\n[docs]: https://example.invalid/release\n",
        );
        let mut chat = Transcript::default();
        chat.push(Role::Assistant, reply);
        let pages: Vec<_> = (0..chat.display_page_count()).map(|page| render_page(&chat, page)).collect();
        assert!(pages.len() >= 3);
        assert_eq!(pages[0].links, ["https://example.invalid/release"]);
        assert!(pages[1].spans.iter().any(|span| span.style.strong));
        let expected = format!("Opening\n\n{emphasized}end bold\n\n{code}\nPreview");
        assert!(pages.iter().all(|page| {
            let full = page.copies.iter().find(|item| item.label == "Copy message").unwrap();
            assert_eq!(full.text.as_str(), expected);
            assert!(page.text.len() < 50 * 1024);
            page.spans.iter().map(|span| span.length).sum::<usize>() == page.text.encode_utf16().count()
        }));
        let code_pages: Vec<_> = pages.iter().filter(|page| page.spans.iter().any(|span| {
            matches!(span.style.face, Face::CodeBlock | Face::CodeToken(_))
        })).collect();
        assert!(code_pages.len() > 1);
        assert!(code_pages[1].spans.iter().any(|span| matches!(span.style.face, Face::CodeToken(_))));
        for page in code_pages {
            assert!(page.copies.iter().any(|item| item.label == "Copy code" && item.text.as_str() == code));
        }
        let last = pages.last().unwrap();
        assert_eq!(last.images[0].source, ImageSource::Workspace("preview.png".into()));
        assert_eq!(last.text.encode_utf16().nth(last.images[0].offset), Some(0xfffc));
    }

    #[test]
    fn long_live_reply_renders_markdown_after_finishing() {
        let mut chat = Transcript::default();
        let update = || super::super::Update::Reply(
            Role::Assistant, "reply".into(), 0, super::super::Attribution::default(),
        );
        let text = "🦀".repeat(super::super::VIEW_BYTES / 2);
        chat.apply(update(), format!("**{text}"));
        let last = chat.display_page_count() - 1;
        assert!(!render_page(&chat, last).spans.iter().any(|span| span.style.strong));
        chat.apply(update(), "**".into());
        assert!(chat.finish_reply());
        let last = chat.display_page_count() - 1;
        let page = render_page(&chat, last);
        assert!(page.spans.iter().any(|span| span.style.strong));
        assert_eq!(page.copies[0].text.as_str(), text);
    }

    #[test]
    fn popup_markdown_keeps_labels_and_only_requested_web_actions() {
        let source = "## Next\n\n**Check** `cargo test` and [docs](https://example.invalid/plan).\n\n\
            [Local notes](notes.md) [Open file](file:///tmp/private) ![Local image](preview.png) \
            ![Web image](https://example.invalid/preview.png)";
        let plan = popup_markdown(source, true);
        let explanation = popup_markdown(source, false);
        assert_eq!(plan.text, explanation.text);
        assert!(plan.text.contains("Check cargo test and docs."));
        assert!(plan.text.contains("Local notes Open file"));
        assert!(plan.text.contains("Image · Local image"));
        assert!(plan.text.contains("Image · Web image"));
        assert!(plan.spans.iter().any(|span| span.style.strong));
        assert!(plan.spans.iter().any(|span| span.style.face == Face::InlineCode));
        assert!(plan.images.is_empty() && explanation.images.is_empty());
        assert_eq!(plan.links, ["https://example.invalid/plan", "https://example.invalid/preview.png"]);
        assert!(explanation.links.is_empty());
        assert!(popup_markdown(&"🦀 ".repeat(DISPLAY_LIMIT), false).text.len() <= DISPLAY_LIMIT);
    }

    #[test]
    fn popup_descriptions_render_markdown_without_interpreting_metadata() {
        let rendered = popup_markdown_sections([
            ("💻 Project /tmp/*fixture*", "Read **the guide** at [this link](https://example.invalid/guide)."),
            ("Plan `today`", "Use `inspect` now."),
        ]);
        assert_eq!(
            rendered.text.trim_end(),
            "💻 Project /tmp/*fixture*\nRead the guide at this link.\n\nPlan `today`\nUse inspect now."
        );
        assert!(rendered.spans.iter().any(|span| span.style.strong));
        assert!(rendered.spans.iter().any(|span| span.style.face == Face::InlineCode));
        assert!(rendered.links.is_empty());
    }

    #[test]
    fn preserves_inline_image_offsets_captions_and_external_links() {
        let mut page = Transcript::default();
        page.push_with_images(Role::User, "🦀 Attached".into(), vec!["/tmp/input.PNG".into()]);
        page.push(Role::Assistant, "🦀 ![Local *preview*](img.png)\n\n![Reference](https://example.com/img.png)\n\n![Rejected](../private.png)".into());
        let rendered = render(&page);
        let units = rendered.text.encode_utf16().collect::<Vec<_>>();
        assert_eq!(rendered.images.len(), 2);
        assert_eq!(rendered.images[0].source, ImageSource::Attachment("/tmp/input.PNG".into()));
        assert_eq!(rendered.images[1].source, ImageSource::Workspace("img.png".into()));
        assert!(rendered.images.iter().all(|image| units[image.offset] == 0xfffc));
        assert_eq!(rendered.links, ["img.png", "https://example.com/img.png"]);
        assert!(rendered.text.contains("Local preview"));
        assert!(rendered.text.contains("Image · Reference"));
        assert!(rendered.text.contains("Image · Rejected"));
        assert!(rendered.copies.iter().all(|item| !item.text.contains(IMAGE_SLOT)));
    }

    #[test]
    fn previews_standalone_workspace_image_links_and_keeps_the_labels() {
        let mut page = Transcript::default();
        page.push(Role::Assistant, concat!(
            "[Screenshot](<screenshots/Run 1.png>)\n\n",
            "See [another screenshot](second.png) for details.\n\n",
            "[Remote image](https://example.invalid/image.png)\n\n",
            "[Parent image](../private.png)\n\n",
            "[![Linked thumbnail](thumb.png)](original.png)",
        ).into());
        let rendered = render(&page);
        let sources: Vec<_> = rendered.images.iter().map(|image| &image.source).collect();
        assert_eq!(sources, [
            &ImageSource::Workspace("screenshots/Run 1.png".into()),
            &ImageSource::Workspace("thumb.png".into()),
        ]);
        assert!(rendered.text.contains("Screenshot"));
        assert!(rendered.links.iter().any(|link| link == "screenshots/Run 1.png"));
        assert!(rendered.text.contains("See another screenshot for details."));
        assert!(rendered.copies.iter().all(|item| !item.text.contains(IMAGE_SLOT)));
    }

    #[test]
    fn tool_calls_start_collapsed_and_keep_their_details_on_demand() {
        let mut transcript = Transcript::default();
        transcript.push(Role::Assistant, "I’ll check.".into());
        transcript.push(Role::Detail("Tool"), "Tracker · get_issue · outcome unknown\n\n{\"issue\":\"DEMO-254\"}".into());
        transcript.push(Role::Detail("Result"), "A tool result".into());
        transcript.push(Role::Detail("Command"), "echo fixture".into());
        transcript.push(Role::Detail("Tool error"), "An error".into());
        transcript.push(Role::Detail("Guard"), "An important warning".into());
        transcript.push(Role::Claude, "Here is the update.".into());
        transcript.push(Role::Detail("Result"), "Another result".into());
        let history = Transcript::from_history_entries(transcript.clone().into_history_entries());
        for transcript in [&transcript, &history] {
            let view = render(transcript);
            for text in ["▸ Tracker · get_issue · outcome unknown", "▸ Command · echo fixture · error",
                "▸ Tool output", "An important warning", "Here is the update."] {
                assert!(view.text.contains(text), "{text}");
            }
            for text in ["DEMO-254", "A tool result", "An error", "Another result"] {
                assert!(!view.text.contains(text), "{text}");
            }
            assert!(view.links.contains(&"kraken-tool-group:1".into()));
            assert!(view.links.contains(&"kraken-tool-group:7".into()));
            assert_eq!(transcript.toggle_tool_group(2), None);
            assert_eq!(transcript.toggle_tool_group(1), Some(0));
            let expanded = render(transcript);
            assert!(expanded.text.contains("▾ Tracker · get_issue · outcome unknown"));
            assert_eq!(expanded.text.matches("Tracker").count(), 1);
            assert!(expanded.text.contains(r#"{"issue":"DEMO-254"}"#));
            assert!(!expanded.text.contains("An error"));
            assert!(!expanded.text.contains("Another result"));
            assert!(expanded.copies.iter().any(|item| item.label == "Copy output" && item.text.as_str() == "A tool result"));
            assert_eq!(transcript.toggle_tool_group(1), Some(0));
            assert_eq!(transcript.toggle_tool_group(3), Some(0));
            let expanded = render(transcript);
            assert!(expanded.text.contains("▾ Command · echo fixture · error"));
            assert!(expanded.text.contains("An error"));
            assert!(!expanded.text.contains("A tool result"));
            transcript.toggle_tool_group(3).unwrap();
        }

        #[cfg(feature = "desktop")]
        {
            assert_eq!(find_display_page(&history, |text| text.contains("A tool result")), Some((0, Some(1))));
            assert!(!render(&history).text.contains("A tool result"));
        }
    }

    #[test]
    fn new_parallel_tool_result_preserves_the_other_open_row() {
        use super::super::Update;

        let mut live = Transcript::default();
        for id in ["first", "second"] {
            live.apply(Update::Tool(Role::Detail("Tool"), id.into()), format!("Read {id}"));
        }
        live.apply(Update::Tool(Role::Detail("Result"), "second".into()), "Second result".into());
        live.toggle_tool_group(1).unwrap();
        let mut refreshed = live.clone();
        refreshed.toggle_tool_group(1).unwrap();
        for page in [&mut live, &mut refreshed] {
            page.apply(Update::Tool(Role::Detail("Result"), "first".into()), "First result".into());
        }
        refreshed.retain_output_expansion_from(&live);
        for page in [&live, &refreshed] {
            let view = render(page);
            assert!(view.text.contains("▸ Read first") && !view.text.contains("First result"));
            assert!(view.text.contains("▾ Read second") && view.text.contains("Second result"));
            assert_eq!(view.text.matches("Read second").count(), 1);
            assert!(view.copies.iter().any(|item| item.label == "Copy tool call" && item.text.as_str() == "Read second"));
        }
    }

    #[test]
    fn copy_items_keep_code_and_terminal_output_separate_from_display_decorations() {
        let mut page = Transcript::default();
        page.push(Role::User, "🦀 Please check.".into());
        page.push(Role::Assistant, "**Ready.**\n\n```sh\n  echo ok\n```".into());
        let command = " printf '%s' \"$NAME\" |\n sed -n '1p'";
        page.push(Role::Detail("Command"), command.into());
        let output = (1..=18).map(|index| format!("  line {index}\n")).collect::<String>();
        page.push(Role::Detail("Result"), output.clone());
        page.toggle_tool_group(2).unwrap();
        let view = render(&page);
        let items = view.copies.iter().map(|item| (item.label, item.text.as_str())).collect::<Vec<_>>();
        assert_eq!(items, [
            ("Copy message", "🦀 Please check."),
            ("Copy message", "Ready.\n\n  echo ok"),
            ("Copy code", "  echo ok\n"),
            ("Copy command", command),
            ("Copy output", &output),
        ]);
        assert!(view.text.contains("$  printf") && view.text.contains("Show 4 more lines"));
        let offsets = view.copies.iter().map(|item| item.offset).collect::<Vec<_>>();
        let units = view.text.encode_utf16().collect::<Vec<_>>();
        assert_eq!(units[offsets[3]], b'$' as u16);
        assert_eq!(units[offsets[4]], b' ' as u16);
    }

    #[test]
    fn transcript_indents_json_and_keeps_original_copy_payloads() {
        let raw = r#"{"z":["🦀 { [ \"x\"",1.234567890123456789E+99,{},[]],"z":null,"a":"\u0061"}"#;
        let pretty = concat!(
            "{\n  \"z\": [\n    ", r#""🦀 { [ \"x\"""#, ",\n",
            "    1.234567890123456789E+99,\n    {},\n    []\n  ],\n",
            "  \"z\": null,\n  \"a\": \"\\u0061\"\n}",
        );
        let mut chat = Transcript::default();
        chat.push(Role::User, raw.into());
        chat.push(Role::Assistant, raw.into());
        chat.push(Role::Claude, format!("Sample\n\n```JSON\n{raw}\n```"));
        chat.push(Role::Detail("Result"), raw.into());
        chat.toggle_tool_group(3).unwrap();
        let rendered = render(&chat);
        assert_eq!(rendered.text.matches(pretty).count(), 4, "{}", rendered.text);
        assert_eq!(rendered.copies[0].text.as_str(), raw);
        assert_eq!(rendered.copies[1].text.as_str(), raw);
        let code = rendered.copies.iter().find(|copy| copy.label == "Copy code").unwrap();
        assert_eq!(code.text.as_str(), format!("{raw}\n"));
        assert_eq!(rendered.copies.last().unwrap().text.as_str(), raw);
        assert!(rendered.spans.iter().any(|span| {
            span.style.face == Face::CodeToken(CodeColor::String)
        }));
    }

    #[test]
    fn incomplete_or_mixed_output_is_literal_until_a_complete_object_arrives() {
        let mut chat = Transcript::default();
        let update = || super::super::Update::Reply(
            Role::Assistant, "json".into(), 0, super::super::Attribution::default(),
        );
        chat.apply(update(), "```json\n{\"items\":[".into());
        assert!(render(&chat).text.contains("{\"items\":["));
        chat.apply(update(), "true]}\n```".into());
        assert!(render(&chat).text.contains("{\n  \"items\": [\n    true\n  ]\n}"));
        assert!(pretty_json("{\"first\":1}\n{\"second\":2}").is_none());
        assert!(pretty_json("[1,]").is_none());
    }

    #[test]
    fn every_page_of_a_pretty_printed_fence_can_copy_the_original_code() {
        let code = format!("[{}0]\n", "\"item\",".repeat(6000));
        let mut chat = Transcript::default();
        chat.push(Role::Assistant, format!("```json\n{code}```\n\n{}", "x".repeat(8192)));
        let second = render_page(&chat, 1);
        assert!(second.text.contains("  \"item\",\n"));
        assert!(second.copies.iter().any(|copy| {
            copy.label == "Copy code" && copy.text.as_str() == code
        }));
    }

    #[test]
    fn expands_every_page_of_large_output_and_keeps_the_complete_copy() {
        let full = format!("{}End 🦀", "  literal **text** 🦀\n".repeat(6000));
        let mut transcript = Transcript::default();
        transcript.push(Role::Claude, "Here is the output.".into());
        transcript.push(Role::Detail("Tool error"), full.clone());

        assert!(render(&transcript).text.contains("▸ Tool output · error"));
        transcript.toggle_tool_group(1).unwrap();
        let collapsed = render(&transcript);
        assert!(collapsed.text.contains("Show 5987 more lines"));
        assert!(!collapsed.text.contains("End 🦀"));
        assert!(collapsed.links.contains(&"kraken-output:1".into()));

        let first = transcript.toggle_output(1).unwrap();
        transcript.apply(super::super::Update::Reply(
            Role::Claude, "reply".into(), 0, Default::default(),
        ), "Streaming a reply.".into());
        let mut actual = String::new();
        let last = transcript.display_page_count() - 1;
        assert!(last > first + 1);
        for page in first..=last {
            let rendered = render_page(&transcript, page);
            let Some(copy) = rendered.copies.iter().find(|item| item.label == "Copy output") else {
                continue;
            };
            assert_eq!(copy.text.as_str(), full);
            assert!(rendered.text.contains("Show less"));
            assert!(rendered.text.len() <= super::super::VIEW_BYTES + 128);
            let units = rendered.text.encode_utf16().collect::<Vec<_>>();
            for span in rendered.spans.iter().filter(|span| span.style.face == Face::Terminal) {
                actual.push_str(&String::from_utf16(&units[span.offset..span.offset + span.length]).unwrap());
            }
        }
        assert_eq!(actual, format!("Error: {full}"));
        assert_eq!(transcript.toggle_output(1), Some(0));
        assert_eq!(transcript.display_page_count(), 1);
        let collapsed_again = render(&transcript);
        assert!(collapsed_again.text.contains("Show 5987 more lines"));
        assert!(!collapsed_again.text.contains("End 🦀"));
    }

    #[test]
    fn expands_a_single_line_cut_at_the_byte_limit() {
        let text = format!("x{}", "🦀".repeat(800));
        let mut transcript = Transcript::default();
        transcript.push(Role::Detail("Result"), text.clone());
        transcript.toggle_tool_group(0).unwrap();
        let collapsed = render(&transcript);
        assert!(collapsed.text.contains("Show full output"));
        assert_eq!(collapsed.copies[0].text.as_str(), text);
        assert_eq!(transcript.toggle_output(0), Some(0));
        assert!(render(&transcript).text.contains(&text));
    }

    #[test]
    fn keeps_expanded_json_and_original_copy_when_the_owner_refreshes_history() {
        let raw = format!("[{}0]", "\"test\",".repeat(6000));
        let formatted = pretty_json(&raw).unwrap();
        assert!(formatted.len() > super::super::VIEW_BYTES);
        let original = || {
            let mut transcript = Transcript::default();
            transcript.push(Role::Detail("Result"), raw.clone());
            transcript
        };
        let previous = original();
        previous.toggle_tool_group(0).unwrap();
        assert!(render(&previous).text.contains("Show 5989 more lines"));
        previous.toggle_output(0).unwrap();

        let mut refreshed = original();
        refreshed.push(Role::Assistant, "Finished.".into());
        refreshed.retain_output_expansion_from(&previous);
        assert_eq!(refreshed.display_page_count(), 2);
        for page in 0..2 {
            let rendered = render_page(&refreshed, page);
            assert!(rendered.text.contains("Show less"));
            assert!(rendered.text.contains("  \"test\","));
            assert_eq!(rendered.copies[0].text.as_str(), raw);
        }
    }

    #[test]
    fn guard_stops_render_as_an_alert_card_without_markdown() {
        let mut page = Transcript::default();
        page.push(Role::Detail("Guard"), "Possible prompt injection: **ignore** this\n".into());
        let rendered = render(&page);
        assert!(rendered.text.starts_with("⚠︎  Injection guard stopped this turn\n"));
        assert!(rendered.text.contains("Possible prompt injection: **ignore** this"));
        assert!(!rendered.text.contains("Guard\n"));
        let faces: Vec<_> = rendered.spans.iter().map(|span| span.style.face).collect();
        assert!(faces[..2] == [Face::AlertTitle, Face::Alert]);
    }

    #[test]
    fn user_messages_render_as_unlabeled_bubbles_as_typed() {
        let mut page = Transcript::default();
        page.push(Role::User, "Fix **this**\nplease".into());
        page.push(Role::Assistant, "Done.".into());
        page.push(
            Role::User,
            crate::handoff::squash(&page, "source-123", "Fix it", false, None, "").unwrap(),
        );
        let rendered = render(&page);
        assert!(rendered.text.starts_with("Fix **this**\nplease\n\nCodex\nDone."));
        assert!(rendered.spans[0].style.face == Face::UserBubble);
        assert_eq!(rendered.links, ["kraken-chat:source-123"]);
        assert!(rendered.text.contains("Open source chat\n"));
        assert!(!rendered.text.contains("kraken-chat:"));
    }

    #[test]
    fn notices_and_errors_render_as_cards() {
        let mut page = Transcript::default();
        page.push(Role::Detail("Notice"), "The draft already has eight attachments.".into());
        page.push(Role::Detail("Error"), "Usage limit reached".into());
        let rendered = render(&page);
        assert!(rendered.text.contains("ⓘ  The draft already has eight attachments."));
        assert!(rendered.text.contains("⚠︎  The turn stopped with an error\nUsage limit reached"));
        assert!(!rendered.text.contains("Notice\n") && !rendered.text.contains("Error\n"));
        assert!(rendered.spans.iter().any(|span| span.style.face == Face::Notice));
    }

    #[test]
    fn native_markdown_preserves_readable_text_and_excludes_non_web_link_actions() {
        let mut page = Transcript::default();
        page.push(Role::Assistant,
            "## Checkout 🦀\n\n**Ready** with `git status`. [Git](https://git-scm.com/) [local](file:///etc/passwd)\n\n- [x] Checked\n- [ ] Pending\n\n```sh\ngit diff\n```".into());
        page.push(
            Role::Detail("Result"),
            "# literal stdout\n**literally bold markers**".into(),
        );
        page.toggle_tool_group(1).unwrap();
        let rendered = render(&page);
        assert!(rendered.text.contains("Checkout 🦀"));
        assert!(rendered.text.contains("Ready with git status. Git local"));
        assert!(rendered.text.contains("☑ Checked"));
        assert!(rendered.text.contains("git diff"));
        assert!(
            rendered
                .text
                .contains("# literal stdout\n**literally bold markers**")
        );
        assert_eq!(rendered.links, ["https://git-scm.com/", "kraken-tool-group:1"]);
        assert!(
            rendered
                .spans
                .iter()
                .any(|span| span.style.face == Face::Heading(2))
        );
        let link = rendered
            .spans
            .iter()
            .find(|span| span.link == Some(0))
            .unwrap();
        assert_eq!(
            String::from_utf16(
                &rendered
                    .text
                    .encode_utf16()
                    .skip(link.offset)
                    .take(link.length)
                    .collect::<Vec<_>>()
            )
            .unwrap(),
            "Git"
        );
    }
}
