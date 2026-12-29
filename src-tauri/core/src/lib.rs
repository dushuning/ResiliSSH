//! ResiliSSH 的核心：传输引擎、断点与续传、已保存的服务器、历史、命令行。
//!
//! 这个库不依赖任何界面框架。图形界面（上一级目录的 Tauri 应用）和命令行工具 `resiliss`
//! 都只是它的外壳：界面把用户操作翻译成这里的调用，再把结果和进度显示出来。
//! 这样引擎可以脱离窗口单独测试，命令行工具也不必背着界面的依赖。

pub mod activity;
pub mod checkpoint;
pub mod checkpoint_store;
pub mod cli;
pub mod command_error;
pub mod connection;
mod destination;
pub mod download_checkpoint;
pub mod history;
pub mod i18n;
pub mod job;
pub mod local_files;
pub mod netwatch;
pub mod power;
pub mod probe;
pub mod profiles;
pub mod remote_browse;
pub mod report;
pub mod resume;
pub mod retry;
pub mod runner;
pub mod saved_batch;
pub mod secrets;
pub mod sftp;
pub mod ssh_config;
pub mod staging_cleanup;
pub mod stall;
pub mod storage;

#[cfg(test)]
mod e2e_tests;
