//! Prompt content assembly and attachment I/O.

use std::{collections::HashSet, path::Path};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use url::Url;
use viz_protocol::{Prompt, PromptAnchor, PromptRef, VizUri};

use crate::{
    Capabilities, Error,
    error::Result,
    schema::{AudioContent, ContentBlock, ImageContent, ResourceLink, TextContent},
};

/// Builds text and resource blocks from the prompt's typed Markdown links.
///
/// Threads, tasks, and models stay inline links to their canonical `viz://`
/// URIs, which the harness can pass back to viz tools, without a resource
/// block the harness could not fetch. Skills become `$name`.
///
/// # Errors
/// Returns an error for an invalid attachment path or unreadable attachment.
pub async fn build_prompt(
    prompt: &Prompt,
    cwd: &Path,
    attachments: &[StoredAttachment],
    capabilities: &Capabilities,
) -> Result<Vec<ContentBlock>> {
    let bytes = load_attachments(attachments, capabilities).await?;
    let (description, resources) = render_text(prompt, cwd, attachments)?;
    let mut blocks = vec![ContentBlock::Text(TextContent::new(description))];
    blocks.extend(resources);
    push_media(&mut blocks, attachments, &bytes, capabilities);
    Ok(blocks)
}

fn render_text(
    prompt: &Prompt,
    cwd: &Path,
    attachments: &[StoredAttachment],
) -> Result<(String, Vec<ContentBlock>)> {
    let mut description = String::new();
    let mut resources = Vec::new();
    let mut emitted = HashSet::new();
    let mut end = 0;
    for anchor in prompt.anchors() {
        description.push_str(&prompt.text[end..anchor.range.start]);
        end = anchor.range.end;
        let label = anchor.label.replace(['[', ']'], " ");
        if let Some(uri) = inline_uri(anchor.target) {
            push_link(&mut description, &label, &uri.to_string());
            continue;
        }
        if let Some(target) = resource_link(&anchor, cwd, attachments)? {
            push_link(&mut description, &label, &target.uri);
            if emitted.insert(anchor.index) {
                resources.push(ContentBlock::ResourceLink(target));
            }
        } else if let PromptRef::Skill { name } = anchor.target {
            // Harnesses invoke a skill by `$name` in the prompt text.
            description.push('$');
            description.push_str(name);
        } else {
            description.push_str(&anchor.label);
        }
    }
    description.push_str(&prompt.text[end..]);
    Ok((description, resources))
}

fn push_link(description: &mut String, label: &str, uri: &str) {
    description.push('[');
    description.push_str(label);
    description.push_str("](<");
    description.push_str(uri);
    description.push_str(">)");
}

/// References the harness can resolve itself stay inline.
fn inline_uri(target: &PromptRef) -> Option<VizUri> {
    match target {
        PromptRef::Thread { thread } => Some(VizUri::Thread {
            thread: *thread,
            entry: None,
        }),
        PromptRef::Task { task } => Some(VizUri::Task { task: *task }),
        PromptRef::Model {
            harness,
            model,
            thinking,
        } => Some(VizUri::Model {
            harness: harness.clone(),
            model: model.clone(),
            thinking: thinking.clone(),
        }),
        PromptRef::File { .. }
        | PromptRef::Attachment { .. }
        | PromptRef::Link { .. }
        | PromptRef::Skill { .. }
        | PromptRef::Environment { .. } => None,
    }
}

/// References the harness cannot resolve become file or external resources.
fn resource_link(
    anchor: &PromptAnchor<'_>,
    cwd: &Path,
    attachments: &[StoredAttachment],
) -> Result<Option<ResourceLink>> {
    match anchor.target {
        PromptRef::File { path, .. } => Ok(Url::from_file_path(cwd.join(path))
            .ok()
            .map(|uri| ResourceLink::new(path, uri.to_string()))),
        PromptRef::Link { uri, name, title } => {
            Ok(Some(ResourceLink::new(name, uri).title(title.clone())))
        }
        PromptRef::Attachment { id, name, .. } => attachments
            .iter()
            .find(|item| &item.id == id && &item.name == name)
            .map(|item| {
                file_uri(&item.path).map(|uri| {
                    ResourceLink::new(name, uri.to_string()).mime_type(item.mime.clone())
                })
            })
            .transpose(),
        PromptRef::Thread { .. }
        | PromptRef::Task { .. }
        | PromptRef::Model { .. }
        | PromptRef::Skill { .. }
        | PromptRef::Environment { .. } => Ok(None),
    }
}

fn push_media(
    blocks: &mut Vec<ContentBlock>,
    attachments: &[StoredAttachment],
    bytes: &[Option<Vec<u8>>],
    capabilities: &Capabilities,
) {
    let mut emitted = HashSet::new();
    for (attachment, bytes) in attachments.iter().zip(bytes) {
        let Some(bytes) = bytes else {
            continue;
        };
        if !emitted.insert(attachment.id.as_str()) {
            continue;
        }
        if capabilities.image && attachment.mime.starts_with("image/") {
            blocks.push(ContentBlock::Image(ImageContent::new(
                BASE64_STANDARD.encode(bytes),
                &attachment.mime,
            )));
        } else if capabilities.audio && attachment.mime.starts_with("audio/") {
            blocks.push(ContentBlock::Audio(AudioContent::new(
                BASE64_STANDARD.encode(bytes),
                &attachment.mime,
            )));
        }
    }
}

fn file_uri(path: &Path) -> Result<Url> {
    Url::from_file_path(path).map_err(|()| Error::Path(path.to_owned()))
}

async fn load_attachments(
    attachments: &[StoredAttachment],
    capabilities: &Capabilities,
) -> Result<Vec<Option<Vec<u8>>>> {
    let mut loaded = HashSet::new();
    let mut remaining = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;
    let mut bytes = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let inline = (capabilities.image && attachment.mime.starts_with("image/"))
            || (capabilities.audio && attachment.mime.starts_with("audio/"));
        if inline && loaded.insert(attachment.id.as_str()) {
            let data = tokio::fs::read(&attachment.path)
                .await
                .map_err(|source| Error::Io {
                    operation: "reading prompt attachment",
                    source,
                })?;
            remaining = remaining
                .checked_sub(data.len())
                .ok_or_else(|| Error::Unsupported("prompt attachments exceed media byte limit"))?;
            bytes.push(Some(data));
        } else {
            bytes.push(None);
        }
    }
    Ok(bytes)
}

/// A stored file available to attach to a prompt.
#[derive(Debug, Clone)]
pub struct StoredAttachment {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub path: std::path::PathBuf,
}
