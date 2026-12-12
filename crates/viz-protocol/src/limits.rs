//! Shared wire framing and payload size limits across server, proxy, client,
//! and desktop.

/// One kibibyte in bytes.
pub const KIB: usize = 1024;
/// One mebibyte in bytes.
pub const MIB: usize = 1024 * 1024;

/// Maximum bytes in one ordinary RPC message (`2 MiB`).
///
/// Bulk attachments, previews, and full entries travel whole in ordinary
/// replies, so they use [`MAX_FRAME_BYTES`] instead.
pub const MAX_MESSAGE_BYTES: usize = 2 * MIB;

/// Maximum bytes in one length-prefixed frame.
///
/// One `20 MiB` payload travels as raw bytes; the extra 64 KiB bounds the
/// envelope fields around it without admitting a second whole payload.
pub const MAX_FRAME_BYTES: usize = ATTACHMENT_TOTAL_BYTES + 64 * KIB;

/// Maximum decoded bytes in one content payload (`20 MiB`).
///
/// This bounds a single uploaded blob and the combined attachments on one
/// prompt; it is also the cap a save refuses to exceed.
pub const ATTACHMENT_TOTAL_BYTES: usize = 20 * MIB;

/// Maximum serialized bytes in one prompt (`MAX_MESSAGE_BYTES - 128 KiB`).
///
/// A prompt, and the transcript entry that records it, always fits in one
/// ordinary message; steering input merged into a queued prompt is held to
/// the same bound.
pub const PROMPT_WIRE_BYTES: usize = MAX_MESSAGE_BYTES - 128 * KIB;

/// Maximum serialized entry bytes returned in one transcript page
/// (`MAX_MESSAGE_BYTES - 128 KiB`).
///
/// Leaves headroom for the frame envelope and length prefixes so a full page
/// never exceeds [`MAX_MESSAGE_BYTES`].
pub const PAGE_WIRE_BYTES: usize = MAX_MESSAGE_BYTES - 128 * KIB;

/// Target byte budget for the initial transcript page sent when opening or
/// watching a thread (`256 KiB`), keeping thread switches fast while history
/// prefetches seamlessly on scroll.
pub const FIRST_PAGE_WIRE_BYTES: usize = 256 * KIB;

/// Maximum serialized bytes for a single entry projected onto the control plane
/// before per-kind trimming engages (`64 KiB`).
pub const ENTRY_WIRE_BUDGET: usize = 64 * KIB;

/// Per-field text ceiling (`16 KiB`) applied when trimming oversized prompts,
/// plans, compactions, task results, or tool inputs/outputs on the wire.
pub const TOOL_TEXT_WIRE_BYTES: usize = 16 * KIB;

/// Stored entry size threshold (`1 MiB`) below which clients hydrate trimmed
/// entries automatically over `entry.read` without asking.
pub const AUTO_HYDRATE_ENTRY_BYTES: u64 = MIB as u64;

/// Maximum client-side bytes for one harness question body read through
/// `request.body`. Forms are read only when opened, but this bounds the memory
/// a hostile or broken harness can make a client hold.
pub const REQUEST_BODY_BYTES: usize = 16 * MIB;

/// Encoded diff payload returned by `git.diff`.
pub const GIT_DIFF_BYTES: usize = PAGE_WIRE_BYTES;

/// Maximum UTF-8 bytes returned inline for a text file preview (`512 KiB`).
pub const PREVIEW_TEXT_BYTES: usize = 512 * KIB;

/// Maximum raw bytes returned inline for an image file preview (`10 MiB`).
pub const PREVIEW_IMAGE_BYTES: usize = 10 * MIB;

/// Maximum `limit` accepted by paginated list and search RPCs.
pub const MAX_PAGE_LIMIT: u16 = 200;

/// Default line window size for `files.read` when the caller omits `window`.
pub const DEFAULT_FILE_WINDOW_LINES: u32 = 600;

/// Maximum line window size accepted by `files.read`.
pub const MAX_FILE_WINDOW_LINES: u32 = 2_000;

/// Maximum waits in one `threads.wait`.
pub const MAX_THREAD_WAITS: usize = 256;
