//! Local animation tools with verified output and no source-file replacement.
//!
//! Based on the Ugoira implementation in Media Router (e9c0002), with the
//! same AGPL-3.0 license and local Rust APIs for the desktop app.

mod path_safety;
mod platform;
mod ugoira;
mod util;

const FRAME_CACHE_BUDGET: u64 = 128 * 1024 * 1024;

pub use ugoira::apng::export_apng;
pub use ugoira::compact::{pack as pack_ugoira, restore as restore_ugoira};
pub use ugoira::{
    Options as GifOptions, convert as explore_gif, has_ugoira_metadata,
    inspect_source as inspect_ugoira, verify as verify_gif,
};
