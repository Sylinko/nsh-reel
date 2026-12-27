//! `nsh-reel`: deterministic native UI recording, offline motion review,
//! anchor-aligned comparison, and presentation export for Native Shell (NSH).

pub mod ffmpeg;
pub mod model;
pub mod recorder;
pub mod render;
pub mod review;
pub mod timeline;
pub mod win32;

pub use model::{ReelError, ReviewStatus, TakeManifest};
pub use review::Take;
