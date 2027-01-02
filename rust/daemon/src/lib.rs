//! Headless Yggdryl service daemon library (`DaemonService`, `DaemonHttpServerHandle`, `start_http_server`).

pub mod http;
pub mod service;

pub use http::{DaemonHttpServerHandle, start_http_server};
pub use service::{DaemonService, ModelOverrides};
