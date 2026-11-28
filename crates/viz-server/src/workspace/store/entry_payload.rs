//! Compact page projections for oversized transcript entries.

use viz_protocol::EntryData;

use super::entry_wire::{bound_tool_content, shorten};

pub(super) fn project(entry: &mut EntryData) {
    shorten(entry, true);
    bound_tool_content(entry);
}
