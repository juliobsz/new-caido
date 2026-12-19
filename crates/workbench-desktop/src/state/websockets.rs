//! Shared desktop state hooks for WebSocket History.
//!
//! The page owns its selection and filter so it remains alive while the shell
//! navigates. Core readers and engine events are kept behind the page boundary.
