use std::ops::Range;

use codex_codes::{GeneratedImageRef, ThreadItem, ThreadItemPayload, UserInput};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use t2code_harness::{
    ActivityStatus, AgentActivity, AgentActivityKind, AssistantContentBlock, ImageSource,
    ThreadMessage, ThreadMessageContent,
};

use super::activity::{
    command_status, display_command, file_change_activities, mcp_output, mcp_status,
};

/// Converts a Codex item to the shared message model used by history and live updates.
pub(super) fn normalize_item(item: ThreadItem) -> Vec<ThreadMessage> {
    let (id, content) = match item.payload {
        ThreadItemPayload::UserMessage { id, content, .. } => {
            let text = content
                .into_iter()
                .filter_map(|part| match part {
                    UserInput::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            (id, ThreadMessageContent::User { text })
        }
        ThreadItemPayload::AgentMessage { id, text, .. } => (
            id,
            ThreadMessageContent::Assistant {
                blocks: vec![AssistantContentBlock::Markdown(text)],
            },
        ),
        ThreadItemPayload::CommandExecution {
            id,
            command,
            aggregated_output,
            exit_code,
            status,
            ..
        } => (
            id,
            ThreadMessageContent::Activity(AgentActivity {
                status: Some(command_status(status)),
                kind: AgentActivityKind::CommandExecution {
                    display_command: display_command(&command),
                    command,
                    output: aggregated_output.filter(|output| !output.is_empty()),
                    exit_code: exit_code.and_then(|code| i32::try_from(code).ok()),
                },
            }),
        ),
        ThreadItemPayload::FileChange {
            id,
            changes,
            status,
        } => {
            return file_change_activities(&id, changes, status)
                .into_iter()
                .map(|(id, activity)| ThreadMessage {
                    id,
                    content: ThreadMessageContent::Activity(activity),
                })
                .collect();
        }
        ThreadItemPayload::McpToolCall {
            id,
            server,
            tool,
            arguments,
            result,
            error,
            status,
            ..
        } => {
            let output = result
                .map(|result| mcp_output(result.content))
                .filter(|output| !output.is_empty())
                .or_else(|| error.map(|error| error.message));
            (
                id,
                ThreadMessageContent::Activity(AgentActivity {
                    status: Some(mcp_status(status)),
                    kind: AgentActivityKind::McpCall {
                        server,
                        tool,
                        input: arguments,
                        output,
                    },
                }),
            )
        }
        ThreadItemPayload::ImageGeneration {
            id,
            image,
            saved_path,
            status,
            ..
        } => {
            let source = if let Some(path) = saved_path {
                ImageSource::Path(path.0)
            } else {
                match image {
                    GeneratedImageRef::File { .. } => ImageSource::Unavailable,
                    GeneratedImageRef::Inline { result } => {
                        let data = result
                            .strip_prefix("data:")
                            .and_then(|data| data.split_once(',').map(|(_, data)| data))
                            .unwrap_or(&result);
                        ImageSource::Base64(data.to_owned())
                    }
                }
            };
            (
                id,
                ThreadMessageContent::Activity(AgentActivity {
                    status: Some(if status == "completed" {
                        ActivityStatus::Completed
                    } else {
                        ActivityStatus::Running
                    }),
                    kind: AgentActivityKind::Image { source },
                }),
            )
        }
        ThreadItemPayload::ImageView { id, path } => (
            id,
            ThreadMessageContent::Activity(AgentActivity {
                status: None,
                kind: AgentActivityKind::Image {
                    source: ImageSource::Path(path.0),
                },
            }),
        ),
        _ => return Vec::new(),
    };

    vec![ThreadMessage { id, content }]
}

pub(super) fn normalize_history_item(item: ThreadItem) -> Vec<ThreadMessage> {
    normalize_item(item)
        .into_iter()
        .filter(|message| !message_is_empty(message))
        .collect()
}

pub(super) fn normalize_history_items(
    items: impl IntoIterator<Item = ThreadItem>,
) -> Vec<ThreadMessage> {
    let mut messages: Vec<ThreadMessage> = Vec::new();
    let mut pending_images: Option<(usize, String, Vec<ImageSource>)> = None;

    for item in items {
        let image = match &item.payload {
            ThreadItemPayload::ImageGeneration {
                image, saved_path, ..
            } => Some(generated_image_source(image, saved_path.as_ref())),
            ThreadItemPayload::ImageView { path, .. } => Some(ImageSource::Path(path.0.clone())),
            _ => None,
        };

        if let Some(source) = image {
            if let Some((index, text, sources)) = pending_images
                .as_mut()
                .filter(|(_, text, sources)| sources.len() < markdown_image_count(text))
            {
                sources.push(source);
                messages[*index].content = ThreadMessageContent::Assistant {
                    blocks: assistant_blocks(text, sources),
                };
                continue;
            }
            pending_images = None;
        } else {
            pending_images = None;
        }

        let normalized = normalize_history_item(item);
        for message in normalized {
            if let ThreadMessageContent::Assistant { blocks } = &message.content {
                let text = blocks
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContentBlock::Markdown(text) => Some(text.as_str()),
                        AssistantContentBlock::Image { .. } => None,
                    })
                    .collect::<String>();
                if !markdown_image_ranges(&text).is_empty() {
                    pending_images = Some((messages.len(), text, Vec::new()));
                }
            }
            messages.push(message);
        }
    }
    messages
}

pub(super) fn assistant_blocks(
    text: &str,
    image_sources: &[ImageSource],
) -> Vec<AssistantContentBlock> {
    let ranges = markdown_image_ranges(text);
    if ranges.is_empty() || image_sources.is_empty() {
        return vec![AssistantContentBlock::Markdown(text.to_owned())];
    }

    let mut blocks = Vec::new();
    let mut cursor = 0;
    for (range, source) in ranges.into_iter().zip(image_sources) {
        if range.start < cursor {
            continue;
        }
        if range.start > cursor {
            blocks.push(AssistantContentBlock::Markdown(
                text[cursor..range.start].to_owned(),
            ));
        }
        blocks.push(AssistantContentBlock::Image {
            source: source.clone(),
            alt_text: image_alt_text(text, &range),
        });
        cursor = range.end;
    }
    if cursor < text.len() {
        blocks.push(AssistantContentBlock::Markdown(text[cursor..].to_owned()));
    }
    blocks
}

pub(super) fn markdown_image_count(text: &str) -> usize {
    markdown_image_ranges(text).len()
}

fn image_alt_text(text: &str, range: &Range<usize>) -> String {
    let markdown = &text[range.clone()];
    let Some(start) = markdown.find("![") else {
        return String::new();
    };
    let Some(end) = markdown[start + 2..].find(']') else {
        return String::new();
    };
    markdown[start + 2..start + 2 + end].to_owned()
}

fn markdown_image_ranges(text: &str) -> Vec<Range<usize>> {
    let mut starts = Vec::new();
    let mut ranges = Vec::new();
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::Image { .. }) => starts.push(range.start),
            Event::End(TagEnd::Image) => {
                if let Some(start) = starts.pop() {
                    ranges.push(start..range.end);
                }
            }
            _ => {}
        }
    }
    ranges.sort_by_key(|range| range.start);
    ranges
}

pub(super) fn generated_image_source(
    image: &GeneratedImageRef,
    saved_path: Option<&codex_codes::AbsolutePathBuf>,
) -> ImageSource {
    if let Some(path) = saved_path {
        return ImageSource::Path(path.0.clone());
    }
    match image {
        GeneratedImageRef::File { .. } => ImageSource::Unavailable,
        GeneratedImageRef::Inline { result } => {
            let data = result
                .strip_prefix("data:")
                .and_then(|data| data.split_once(',').map(|(_, data)| data))
                .unwrap_or(result);
            ImageSource::Base64(data.to_owned())
        }
    }
}

fn message_is_empty(message: &ThreadMessage) -> bool {
    match &message.content {
        ThreadMessageContent::User { text } => text.is_empty(),
        ThreadMessageContent::Assistant { blocks } => blocks.iter().all(|block| match block {
            AssistantContentBlock::Markdown(text) => text.is_empty(),
            AssistantContentBlock::Image { .. } => false,
        }),
        ThreadMessageContent::Activity(activity) => match &activity.kind {
            AgentActivityKind::CommandExecution {
                command, output, ..
            } => command.is_empty() && output.as_deref().unwrap_or_default().is_empty(),
            AgentActivityKind::FileChange { .. } => false,
            AgentActivityKind::ToolCall { input, output, .. }
            | AgentActivityKind::McpCall { input, output, .. } => {
                input.is_null() && output.as_deref().unwrap_or_default().is_empty()
            }
            AgentActivityKind::Image { .. } => false,
        },
    }
}
