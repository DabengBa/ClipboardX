#![forbid(unsafe_code)]

//! Single Source of Truth (SSOT) domain contract layer for ClipboardX.
//!
//! Centralizes domain models, hot/cold storage projections, strongly typed IDs,
//! theme semantic tokens, layout constants, shortcut actions, application settings,
//! multi-monitor display geometry, mutually exclusive window-role registries,
//! standardized domain errors, and cross-subsystem event contracts.

pub mod capabilities;
pub mod clip;
mod clip_title;
pub mod display_space;
pub mod error;
pub mod events;
pub mod html_text;
pub mod interaction;
pub mod redaction;
pub mod settings;
pub mod shortcuts;
pub mod sync_primitives;
pub mod theme;
pub mod tooling;
pub mod totp;
pub mod window_roles;
pub mod workflow;

pub use capabilities::*;
pub use clip::*;
pub use display_space::*;
pub use error::*;
pub use events::*;
pub use html_text::*;
pub use interaction::*;
pub use redaction::*;
pub use settings::*;
pub use shortcuts::*;
pub use sync_primitives::*;
pub use theme::*;
pub use tooling::*;
pub use totp::*;
pub use window_roles::*;
pub use workflow::*;
