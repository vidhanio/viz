//! Prompt content assembly and attachment I/O.

use std::{collections::HashSet, path::Path};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;
use url::Url;
use viz_protocol::{Prompt, PromptAnchor, PromptRef, VizUri};

use crate::{
    Capabilities, Error,
    error::Result,
    schema::{
        AudioContent, BlobResourceContents, ContentBlock, EmbeddedResource,
        EmbeddedResourceResource, ImageContent, MediaType, ResourceLink, TextContent,
        TextResourceContents,
    },
};

/// Maximum file or attachment size embedded inline when the harness supports
/// `promptCapabilities.embeddedContext`.
const MAX_EMBEDDED_CONTEXT_BYTES: usize = 256 * 1024;

/// A prompt rendered into the exact ACP content blocks a session is sent.
///
/// The blocks freeze every external input at claim time — including embedded
/// workspace file text and attachment bytes — so an initial send and its
/// replay carry identical bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FrozenPrompt(Vec<ContentBlock>);

impl FrozenPrompt {
    /// Builds text and resource blocks from the prompt's typed Markdown links.
    ///
    /// Threads and models stay inline links to their canonical `viz://` URIs,
    /// which the harness can pass back to viz tools, without a resource block
    /// the harness could not fetch.
    ///
    /// # Errors
    /// Returns an error for an invalid attachment path or unreadable
    /// attachment.
    pub(crate) async fn render(
        prompt: &Prompt,
        cwd: &Path,
        attachments: &[StoredAttachment],
        capabilities: &Capabilities,
    ) -> Result<Self> {
        let bytes = load_attachments(attachments, capabilities).await?;
        let (description, resources) = render_text(prompt, cwd, attachments, capabilities).await?;
        let mut blocks = vec![ContentBlock::Text(TextContent::new(description))];
        blocks.extend(resources);
        push_media(&mut blocks, attachments, &bytes, capabilities);
        Ok(Self(blocks))
    }

    /// Leads this prompt with `instructions` still owed and `context`.
    pub fn lead(&mut self, instructions: Option<&str>, context: Option<&str>) {
        let mut preamble = String::new();
        for text in [instructions, context].into_iter().flatten() {
            preamble.push_str(text.trim_end());
            preamble.push_str("\n\n");
        }
        if preamble.is_empty() {
            return;
        }
        match self.0.first_mut() {
            Some(ContentBlock::Text(text)) => text.text.insert_str(0, &preamble),
            _ => self.0.insert(0, ContentBlock::from(preamble)),
        }
    }

    pub(crate) fn into_blocks(self) -> Vec<ContentBlock> {
        self.0
    }
}

async fn render_text(
    prompt: &Prompt,
    cwd: &Path,
    attachments: &[StoredAttachment],
    capabilities: &Capabilities,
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
                let block = resource_block(&anchor, cwd, attachments, capabilities, target).await;
                resources.push(block);
            }
        } else {
            description.push_str(&anchor.label);
        }
    }
    description.push_str(&prompt.text[end..]);
    Ok((description, resources))
}

async fn resource_block(
    anchor: &PromptAnchor<'_>,
    cwd: &Path,
    attachments: &[StoredAttachment],
    capabilities: &Capabilities,
    fallback: ResourceLink,
) -> ContentBlock {
    if !capabilities.embedded_context {
        return ContentBlock::ResourceLink(fallback);
    }
    let uri = fallback.uri.as_str();
    let embedded = match anchor.target {
        PromptRef::File {
            path,
            directory: false,
        } => embed_text_file(&cwd.join(path), uri, None).await,
        PromptRef::Attachment { id, name, .. } => {
            if let Some(item) = attachments
                .iter()
                .find(|item| &item.id == id && &item.name == name)
                && !item.mime.starts_with("image/")
                && !item.mime.starts_with("audio/")
            {
                embed_attachment_file(&item.path, uri, &item.mime).await
            } else {
                None
            }
        }
        PromptRef::File {
            directory: true, ..
        }
        | PromptRef::Link { .. }
        | PromptRef::Thread { .. }
        | PromptRef::Model { .. }
        | PromptRef::Environment { .. } => None,
    };
    embedded.map_or(ContentBlock::ResourceLink(fallback), |resource| {
        ContentBlock::Resource(EmbeddedResource::new(resource))
    })
}

async fn embed_text_file(
    path: &Path,
    uri: &str,
    mime: Option<&str>,
) -> Option<EmbeddedResourceResource> {
    let bytes = read_bounded(path, MAX_EMBEDDED_CONTEXT_BYTES).await?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let contents = TextResourceContents::new(text, uri).mime_type(mime.map(MediaType::new));
    Some(EmbeddedResourceResource::TextResourceContents(contents))
}

async fn embed_attachment_file(
    path: &Path,
    uri: &str,
    mime: &str,
) -> Option<EmbeddedResourceResource> {
    let bytes = read_bounded(path, MAX_EMBEDDED_CONTEXT_BYTES).await?;
    if !bytes.contains(&0)
        && let Ok(text) = String::from_utf8(bytes.clone())
    {
        return Some(EmbeddedResourceResource::TextResourceContents(
            TextResourceContents::new(text, uri).mime_type(MediaType::new(mime)),
        ));
    }
    Some(EmbeddedResourceResource::BlobResourceContents(
        BlobResourceContents::new(BASE64_STANDARD.encode(bytes), uri)
            .mime_type(MediaType::new(mime)),
    ))
}

async fn read_bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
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
        PromptRef::Thread { .. } | PromptRef::Model { .. } | PromptRef::Environment { .. } => {
            Ok(None)
        }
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
        if !emitted.insert(&attachment.id) {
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
        if inline && loaded.insert(&attachment.id) {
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
    pub id: viz_protocol::BlobDigest,
    pub name: String,
    pub mime: String,
    pub path: std::path::PathBuf,
}
