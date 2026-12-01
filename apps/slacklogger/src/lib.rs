//! SlackLogger's HTTP application library.
//!
//! The CLI owns process configuration and binding.  This crate exposes the
//! router so that the same authenticated surface can be exercised by contract
//! tests without starting a listener.

pub mod api;
pub mod attachment_cli;
pub mod attachment_delivery;
pub mod attachment_key;
pub mod avatar_runtime;
pub mod browser_entry;
pub mod browser_runtime;
pub mod browser_ui;
pub mod custom_emoji;
pub mod dev_ui;
pub mod directory_runtime;
pub mod filecontent;
pub mod membership_runtime;
mod membership_source;
pub mod mention_viewers;
pub mod production_admission;
pub mod production_readiness;
pub mod trial_admin;
pub mod workspace_icon;

pub use filecontent::{
    ContentProviderError, D0_CRYPTO_FORMAT, D0_KEY_VERSION, EncryptedObjectProvider,
    LocalEncryptedObjectProvider, MAX_CONCURRENT_DECRYPTIONS, MAX_DECRYPT_WAIT,
    MAX_FILE_CONTENT_BYTES,
};
