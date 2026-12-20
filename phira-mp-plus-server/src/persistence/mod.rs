//! Persistence infrastructure.
//!
//! PostgreSQL is the single persistence authority. This module contains typed
//! persistence envelopes, the ordered direct-PostgreSQL writer, queue
//! diagnostics, the high-frequency batch writer for Touch/Judge data and
//! schema contracts.

pub mod admin;
pub mod benchmark;
pub mod diagnostics;
pub mod events;
pub mod high_frequency;
pub mod legacy;
pub mod message;
pub mod pipeline;
pub mod queries;
pub mod rounds;
pub mod schema;
pub mod stats;
pub mod telemetry;
pub mod users;
pub mod worker;

pub use benchmark::{
    BenchmarkReportHistoryQuery, BenchmarkReportHistoryRow, BenchmarkReportPersistenceRecord,
};
pub use diagnostics::{PersistencePipeline, PersistenceQueueHealth};
pub use message::PersistenceEvent;
pub use stats::{PersistenceLatencyStats, PersistenceStats, PersistenceTraceEntry};
pub use worker::{PersistenceError, PersistenceHealth, PersistenceWorker};
