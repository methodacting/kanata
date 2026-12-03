//! A parser for configuration language of [kanata](https://github.com/jtroo/kanata), a keyboard remapper.

#[cfg(all(feature = "vimputer_control", feature = "cmd"))]
compile_error!("vimputer_control and cmd cannot be enabled together");

pub mod cfg;
pub mod custom_action;
pub mod gamepad;
pub mod keys;
pub mod layers;
pub mod lsp_hints;
pub mod sequences;
pub mod subset;
pub mod trie;
