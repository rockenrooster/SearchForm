//! SearchForm's engine: the index, the search language, and the file system side (volumes, DrivePool pools,
//! reading folders, change journals). The window is in the binary (`main.rs`).

#![allow(clippy::collapsible_if)]

pub mod engine;
pub mod fs;
pub mod index;
pub mod search;
pub mod win;
